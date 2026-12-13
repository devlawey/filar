//! Read-only allowlist for network devices (#716).
//!
//! The POSIX catalog ([`crate::readonly`]) means nothing on a switch: there
//! are no files, packages or shell, and `ls` would simply be an error. This
//! module is the network counterpart, selected by
//! [`ReadOnlyCatalog::Network`](crate::readonly::ReadOnlyCatalog) with the
//! target's vendor. Like the other catalogs it is compiled in and not
//! configurable: it is a security boundary under the confirmation gate.
//!
//! What passes, per vendor:
//!
//! - **Cisco IOS / IOS-XE / NX-OS:** `show …` (also `sh`, `sho`), `ping`,
//!   `traceroute`, `more <file>` and `dir`. Output filters after `|` only
//!   from [`CISCO_FILTERS`]; `redirect`, `tee`, `append` (they write files)
//!   and NX-OS `>`/`>>` redirection are refused.
//! - **Juniper Junos:** `show …`, `ping`, `traceroute`, `file show`,
//!   `file list`; filters only from [`JUNOS_FILTERS`] (`save`, `append`,
//!   `tee`, `request`, … are refused).
//! - **MikroTik RouterOS:** commands whose verb is `print` or `export`
//!   (without `file=`, which writes a file), `/ping` and
//!   `/tool traceroute`; nothing that also names a changing verb (`set`,
//!   `add`, `remove`, `enable`, `disable`, `reboot`, …); no scripting
//!   (`:`-commands, `[`, `]`, `{`, `}`, `;`, `$`).
//!
//! Everywhere: one command per line (no line breaks, no `;`), printable
//! ASCII only. Everything else — `configure`, `reload`, `write`, `commit`,
//! `delete`, `set`, `request …`, `enable` — is refused before it reaches
//! the device. Over-strictness is intentional (fail closed).

use filar_core::NetVendor;

/// Cisco output filters (`show run | include vlan`). NX-OS adds a few
/// Unix-like ones (`grep`, `head`, `wc`, …) that only read their input.
pub const CISCO_FILTERS: &[&str] = &[
    "include", "inc", "i", "exclude", "exc", "ex", "e", "begin", "beg", "b", "section", "sec", "s",
    "count", "c", "grep", "egrep", "head", "last", "wc", "sort", "uniq", "json", "xml",
    "no-more",
];

/// Junos output filters (`show configuration | display set`).
pub const JUNOS_FILTERS: &[&str] = &[
    "match", "except", "count", "no-more", "display", "last", "find", "trim", "resolve",
    "compare",
];

/// RouterOS verbs that change state; a command naming any of them is
/// refused even if it also says `print`.
const ROUTEROS_CHANGING: &[&str] = &[
    "set", "add", "remove", "enable", "disable", "reset", "reboot", "shutdown", "unset", "move",
    "comment", "edit", "import", "run", "upgrade", "downgrade", "uninstall", "reset-configuration",
    "reset-counters", "reset-counters-all", "send", "fetch", "make-static", "release", "renew",
];

/// Check `command` against the read-only catalog of `vendor`. `Err` holds
/// the reason, worded for the user and the model.
pub fn check_read_only_net(vendor: NetVendor, command: &str) -> Result<(), String> {
    // Validate the text exactly as it will be written to the device:
    // trimming first would let a line break or other whitespace at either
    // end through.
    if command.contains(['\n', '\r']) {
        return Err("one command per call: line breaks are not allowed".into());
    }
    if let Some(c) = command.chars().find(|c| !(c.is_ascii_graphic() || *c == ' ')) {
        return Err(format!("unexpected character {c:?}: only printable ASCII is allowed"));
    }
    let command = command.trim_matches(' ');
    if command.is_empty() {
        return Err("empty command".into());
    }
    match vendor {
        NetVendor::Ios | NetVendor::Iosxe | NetVendor::Nxos => check_cisco(vendor, command),
        NetVendor::Junos => check_junos(command),
        NetVendor::Routeros => check_routeros(command),
    }
}

/// Split `command` on `|` into the command and its filters.
fn split_pipes(command: &str) -> (&str, Vec<&str>) {
    let mut parts = command.split('|');
    let head = parts.next().unwrap_or("").trim();
    (head, parts.map(str::trim).collect())
}

/// Every filter must start with an allowed keyword.
fn check_filters(filters: &[&str], allowed: &[&str], vendor: &str) -> Result<(), String> {
    for filter in filters {
        let word = filter.split_whitespace().next().unwrap_or("");
        if word.is_empty() {
            return Err("an empty output filter after `|`".into());
        }
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(word)) {
            return Err(format!(
                "`| {word}` is not a read-only {vendor} output filter (allowed: {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

/// Cisco file systems (`flash:`, `bootflash:`, `tftp:` …). A `show`,
/// `ping` or `traceroute` naming one can write a file
/// (`show tech-support … output flash:x`); only `more` and `dir` read them.
///
/// Besides the known names (with a stack-member or slot suffix such as
/// `flash-1:` or `usbflash0:`), any `name:` whose name is not plain hex
/// counts as a file system, so an unknown one is refused too; hex-only
/// prefixes are IPv6 groups (`2001:db8::/32`) or times (`10:00`).
fn is_cisco_file_system(word: &str) -> bool {
    let word = word.trim_matches(['"', '\'']).to_ascii_lowercase();
    let Some((fs, _)) = word.split_once(':') else {
        return false;
    };
    if fs.is_empty() {
        return false;
    }
    let base = fs.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-');
    let known = matches!(
        base,
        "flash" | "bootflash" | "usbflash" | "usb" | "slot" | "disk" | "harddisk" | "crashinfo"
            | "nvram" | "tftp" | "ftp" | "sftp" | "scp" | "rcp" | "http" | "https" | "volatile"
            | "logflash" | "webui" | "system" | "tmpsys" | "obfl"
    ) || fs.starts_with("stby-");
    known || !fs.chars().all(|c| c.is_ascii_hexdigit())
}

fn check_cisco(_vendor: NetVendor, command: &str) -> Result<(), String> {
    if command.contains(';') {
        return Err("`;` is not allowed".into());
    }
    // IOS-XE and NX-OS both redirect `show` output to a file with `>`/`>>`.
    if command.contains('>') {
        return Err("output redirection (`>`, `>>`) writes a file on the device".into());
    }
    let (head, filters) = split_pipes(command);
    let mut words = head.split_whitespace();
    let first = words.next().unwrap_or("").to_ascii_lowercase();
    if !matches!(first.as_str(), "more" | "dir") {
        if let Some(fs) = head.split_whitespace().skip(1).find(|w| is_cisco_file_system(w)) {
            return Err(format!(
                "`{fs}` names a file on the device: only `more` and `dir` may read files, other \
                 commands could write one"
            ));
        }
    }
    let allowed = matches!(
        first.as_str(),
        "show" | "sho" | "sh" | "ping" | "traceroute" | "more" | "dir"
    );
    if !allowed {
        return Err(format!(
            "`{first}` is not read-only on this device; allowed: show, ping, traceroute, more, dir"
        ));
    }
    check_filters(&filters, CISCO_FILTERS, "Cisco")
}

fn check_junos(command: &str) -> Result<(), String> {
    if command.contains(';') {
        return Err("`;` is not allowed".into());
    }
    let (head, filters) = split_pipes(command);
    let words: Vec<String> = head.split_whitespace().map(str::to_ascii_lowercase).collect();
    let allowed = match words.first().map(String::as_str) {
        Some("show" | "ping" | "traceroute") => true,
        Some("file") => matches!(words.get(1).map(String::as_str), Some("show" | "list")),
        _ => false,
    };
    if !allowed {
        return Err(format!(
            "`{}` is not read-only on Junos; allowed: show, ping, traceroute, file show, file list",
            words.join(" ")
        ));
    }
    check_filters(&filters, JUNOS_FILTERS, "Junos")
}

fn check_routeros(command: &str) -> Result<(), String> {
    if let Some(c) = command.chars().find(|c| matches!(c, '[' | ']' | '{' | '}' | ';' | '$')) {
        return Err(format!("`{c}` (scripting) is not allowed"));
    }
    // Path components may be separated by spaces or slashes.
    let tokens: Vec<String> = command
        .split(|c: char| c == '/' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.first().is_some_and(|t| t.starts_with(':')) {
        return Err("scripting commands (`:…`) are not allowed".into());
    }
    // The command words come before the first argument (`name=value`,
    // `where`, a bare value after the verb is fine for ping).
    let words: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .take_while(|t| !t.contains('='))
        .collect();
    if let Some(bad) = words.iter().find(|w| ROUTEROS_CHANGING.contains(w)) {
        return Err(format!("`{bad}` changes the device; read-only commands use print or export"));
    }
    // RouterOS accepts any unambiguous prefix of an argument name
    // (`fi=` for `file=`), so dangerous arguments are matched by prefix.
    for token in &tokens {
        // A quote does not change how RouterOS resolves the name.
        let token = token.trim_start_matches(['"', '\'']);
        let Some((name, _)) = token.split_once('=') else {
            if token == "show-sensitive" {
                return Err("`show-sensitive` prints passwords and keys".into());
            }
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if "file".starts_with(name) {
            return Err(format!("`{name}=` (file) writes a file on the device"));
        }
        if "on-event".starts_with(name) {
            return Err(format!("`{name}=` (on-event) runs a script"));
        }
    }
    let verb_ok = match words.as_slice() {
        ["ping", ..] => true,
        ["tool", "traceroute", ..] | ["traceroute", ..] => true,
        _ => words.iter().any(|w| matches!(*w, "print" | "export")),
    };
    if !verb_ok {
        return Err(
            "not a read-only RouterOS command; allowed: … print, … export (without file=), /ping, \
             /tool traceroute"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(vendor: NetVendor, cmds: &[&str]) {
        for c in cmds {
            assert!(check_read_only_net(vendor, c).is_ok(), "{vendor:?} should allow {c:?}: {:?}", check_read_only_net(vendor, c));
        }
    }

    fn refused(vendor: NetVendor, cmds: &[&str]) {
        for c in cmds {
            assert!(check_read_only_net(vendor, c).is_err(), "{vendor:?} should refuse {c:?}");
        }
    }

    #[test]
    fn cisco_allows_show_ping_and_read_filters() {
        for v in [NetVendor::Ios, NetVendor::Iosxe] {
            ok(v, &[
                "show version",
                "sh ip int brief",
                "show running-config | include vlan",
                "show run | section interface GigabitEthernet1/0/1",
                "show logging | begin Dec 13",
                "ping 10.0.0.1 repeat 5",
                "traceroute 10.0.0.1",
                "more flash:config.text",
                "dir flash:",
                "  show version  ",
                "show ipv6 route 2001:db8::/32",
                "show ipv6 neighbors fe80::1",
                "show logging | include 10:00",
                "show tech-support",
            ]);
            refused(v, &[
                "reload",
                "write memory",
                "write erase",
                "configure terminal",
                "conf t",
                "copy running-config startup-config",
                "enable",
                "no shutdown",
                "shutdown",
                "delete flash:old.bin",
                "show run | redirect flash:run.txt",
                "show tech | tee flash:tech.txt",
                "show run | append flash:x",
            "show tech-support > flash:review.txt",
            "show tech-support confidential output flash:review.txt",
            "show tech-support confidential output flash-1:review.txt",
            "show tech-support output stby-flash:x",
            "show tech-support output newfs:x",
            "show running-config bootflash:x",
            "ping tftp:x",
            "\nshow version",
            "show version\n",
            "\u{a0}show version",
                "show version; reload",
                "show version\nreload",
                "",
            ]);
        }
    }

    #[test]
    fn nxos_refuses_file_redirection() {
        ok(NetVendor::Nxos, &["show interface brief", "show run | grep vlan", "show version | json"]);
        refused(NetVendor::Nxos, &["show run > bootflash:run.txt", "show run >> x", "copy run start"]);
    }

    #[test]
    fn junos_allows_show_and_file_reads_only() {
        ok(NetVendor::Junos, &[
            "show interfaces terse",
            "show configuration | display set",
            "show configuration | match vlan",
            "show | compare",
            "show log messages | last 50",
            "ping 10.0.0.1 count 5",
            "file show /var/log/messages",
            "file list /var/tmp",
        ]);
        refused(NetVendor::Junos, &[
            "configure",
            "commit",
            "set system host-name x",
            "delete interfaces ge-0/0/0",
            "request system reboot",
            "file delete /var/tmp/x",
            "show configuration | save /var/tmp/c",
            "show log messages | tee /var/tmp/x",
            "rollback 1",
        ]);
    }

    #[test]
    fn routeros_allows_print_export_and_ping_only() {
        ok(NetVendor::Routeros, &[
            "/ip address print",
            "/ip/address/print",
            "/interface print detail where running=yes",
            "/system resource print",
            "/export",
            "/ip firewall filter export",
            "/ping 10.0.0.1 count=5",
            "/tool traceroute 10.0.0.1",
            "/log print where topics~\"error\"",
        ]);
        refused(NetVendor::Routeros, &[
            "/ip address add address=10.0.0.1/24 interface=ether1",
            "/interface disable ether2",
            "/interface/enable ether2",
            "/system reboot",
            "/system reset-configuration",
            "/ip address remove 0",
            "/export file=backup",
            "/ip address print; /system reboot",
            ":put [/system identity get name]",
            "/system script run myscript",
            "/ip address set 0 disabled=yes",
            "/ip address print file=x",
            "/tool fetch url=http://x",
            "/user print $x",
            "/export fi=review",
            "/export f=review",
            "/log print follow on-event=\"/system identity set name=x\"",
            "/log print follow on-e=myscript",
            "/export show-sensitive",
            "/export \"file=x\"",
            "/export 'fi=x'",
        ]);
    }

    #[test]
    fn non_ascii_and_control_characters_are_refused() {
        refused(NetVendor::Ios, &["show version\u{7}", "show versión"]);
    }
}
