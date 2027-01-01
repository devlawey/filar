//! Replacing the content of an existing file (#824).
//!
//! Like a copy, the new content goes to `<name>.filar-part` and takes the
//! file's name only when it is complete. Unlike a copy, the file is somebody's
//! already, so what belongs to it must survive: a symbolic link stays a link
//! (its target is written), the owner, group and permission bits are carried
//! over, and a change made by someone else since the file was read is not
//! overwritten. When any of that cannot be kept, nothing is replaced and the
//! caller learns what would be lost — it may ask the user and allow it.
//!
//! The last look at the file is taken right before the new one takes its name.
//! Neither POSIX nor SFTP can do both in one step, so a change that lands
//! between the two is still lost; the window is one request wide.
//!
//! Extended attributes, ACLs and the SELinux context are not carried over, and
//! this is not detected. The content never appears in errors or logs.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::copy::{is_not_found, still_there, PART_SUFFIX};
use crate::file_transfer::{EntryKind, FileOwner, FileTransfer, Metadata, PathStyle};

/// What to write, and what the caller allows.
#[derive(Clone, Copy)]
pub struct Replacement<'a> {
    /// The file, or a symbolic link to it.
    pub path: &'a str,
    /// Its content when the caller read it: how a change by someone else is
    /// noticed.
    pub original: &'a [u8],
    /// The new content.
    pub content: &'a [u8],
    /// Replace the file even if it changed since it was read.
    pub allow_changed: bool,
    /// Replace it even if its owner, permissions or hard links are lost.
    pub allow_metadata_loss: bool,
}

impl std::fmt::Debug for Replacement<'_> {
    /// Sizes only, never the content.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replacement")
            .field("path", &self.path)
            .field("original_len", &self.original.len())
            .field("content_len", &self.content.len())
            .field("allow_changed", &self.allow_changed)
            .field("allow_metadata_loss", &self.allow_metadata_loss)
            .finish()
    }
}

/// What the new file cannot take over from the old one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataLoss {
    /// Owner before and after; `None` after means the side did not say.
    pub owner: Option<(Option<FileOwner>, Option<FileOwner>)>,
    /// Permission bits before and after.
    pub mode: Option<(u32, u32)>,
    /// Names of the file (hard links) when there are several: the others keep
    /// the old content.
    pub hard_links: Option<u64>,
}

impl MetadataLoss {
    /// Whether everything is kept.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// One sentence per loss, for the user.
    pub fn describe(&self) -> Vec<String> {
        let who = |o: &Option<FileOwner>| match o {
            Some(o) => format!("{}:{}", o.uid, o.gid),
            None => "unknown".to_string(),
        };
        let mut out = Vec::new();
        if let Some((from, to)) = &self.owner {
            out.push(format!("owner {} becomes {}", who(from), who(to)));
        }
        if let Some((from, to)) = self.mode {
            out.push(format!("permissions {from:04o} become {to:04o}"));
        }
        if let Some(n) = self.hard_links {
            out.push(format!(
                "the file has {n} names (hard links): the others keep the old content"
            ));
        }
        out
    }
}

/// How a replacement ended. Only [`ReplaceOutcome::Replaced`] changed the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// The file has the new content.
    Replaced {
        /// The file written: `path`, or what the link at `path` points to.
        path: String,
        /// Files left behind that the user must be told about (#531).
        leftovers: Vec<String>,
    },
    /// The file is not what the caller read: nothing was replaced.
    Changed,
    /// This would be lost: nothing was replaced.
    WouldLose(MetadataLoss),
}

/// A replacement that failed: the file still has its old content, unless the
/// error names where that was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceError {
    /// What went wrong.
    pub error: String,
    /// Files left behind that the user must be told about (#531).
    pub leftovers: Vec<String>,
    /// Stopped by the caller.
    pub cancelled: bool,
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)?;
        if !self.leftovers.is_empty() {
            write!(f, ". Left behind, remove by hand: {}", self.leftovers.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for ReplaceError {}

/// Error text of a replacement stopped by the caller.
const CANCELLED: &str = "cancelled";

/// Replace the content of an existing regular file.
///
/// `cancel` stops it until the new file takes the old one's name. Reading and
/// writing stop at once; a short request already sent (opening a file, above
/// all) is let finish, so that no handle stays open on the server.
pub async fn replace_content(
    ft: &dyn FileTransfer,
    what: Replacement<'_>,
    cancel: &CancellationToken,
) -> Result<ReplaceOutcome, ReplaceError> {
    let plain = |error: String| ReplaceError {
        cancelled: error == CANCELLED,
        error,
        leftovers: Vec::new(),
    };
    // The real file: renaming over a link would replace the link itself.
    let prepared = async {
        let real = ft.canonicalize(what.path).await.map_err(|e| e.to_string())?;
        regular_file(ft, &real).await?;
        let same = what.allow_changed || unchanged(ft, &real, what.original, cancel).await?;
        Ok::<_, String>((real, same))
    };
    let (real, same) = prepared.await.map_err(plain)?;
    if !same {
        return Ok(ReplaceOutcome::Changed);
    }

    let part = format!("{real}{PART_SUFFIX}");
    // A part left by an earlier crash, or a link planted there, goes first;
    // the part is then created exclusively (as in `copy`, #541 review).
    match ft.remove_file(&part).await {
        Ok(()) => {}
        Err(e) if is_not_found(&e) => {}
        Err(e) => {
            return Err(ReplaceError {
                leftovers: still_there(ft, &part).await.into_iter().collect(),
                ..plain(e.to_string())
            })
        }
    }
    let stop = match write_part(ft, &what, &real, &part, cancel).await {
        Ok(None) => match ft.rename(&part, &real).await {
            Ok(()) => {
                return Ok(ReplaceOutcome::Replaced {
                    path: real,
                    leftovers: ft.take_leftovers(),
                })
            }
            Err(e) => Err(plain(e.to_string())),
        },
        Ok(Some(outcome)) => Ok(outcome),
        Err(error) => Err(plain(error)),
    };
    // Nothing was replaced: the part must go, or the user must know of it.
    let mut leftovers = ft.take_leftovers();
    if ft.remove_file(&part).await.is_err() {
        leftovers.extend(still_there(ft, &part).await);
    }
    match stop {
        Ok(outcome) if leftovers.is_empty() => Ok(outcome),
        Ok(_) => Err(ReplaceError {
            leftovers,
            ..plain("the temporary file could not be removed".into())
        }),
        Err(e) => Err(ReplaceError { leftovers, ..e }),
    }
}

/// Write the part file and give it the old file's owner and permissions.
/// `Ok(Some(_))`: it must not take the old file's place.
async fn write_part(
    ft: &dyn FileTransfer,
    what: &Replacement<'_>,
    real: &str,
    part: &str,
    cancel: &CancellationToken,
) -> Result<Option<ReplaceOutcome>, String> {
    check(cancel)?;
    // Private from its first moment: the old file may be readable by few.
    let mut writer = ft.open_write_private(part).await.map_err(|e| e.to_string())?;
    let write = async {
        writer.write_all(what.content).await?;
        writer.shutdown().await
    };
    let written = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CANCELLED.into()),
        w = write => w,
    };
    // Closed before the rename: Windows and some SFTP servers need it.
    drop(writer);
    written.map_err(|e| format!("write {part}: {e}"))?;

    // As they are now, not as they were before the write.
    let meta = regular_file(ft, real).await?;
    let owner = ft.owner(real).await.map_err(|e| e.to_string())?;
    let loss = carry_over(ft, part, &meta, owner).await?;
    if !loss.is_empty() && !what.allow_metadata_loss {
        return Ok(Some(ReplaceOutcome::WouldLose(loss)));
    }
    // Once more, now that the slow part is over.
    regular_file(ft, real).await?;
    if !what.allow_changed && !unchanged(ft, real, what.original, cancel).await? {
        return Ok(Some(ReplaceOutcome::Changed));
    }
    // The part's name is known to others: another save or copy of the same
    // file may have put its own there. Also proves the write arrived.
    if !unchanged(ft, part, what.content, cancel).await? {
        return Err(format!("{part} was changed by another save or copy of this file"));
    }
    check(cancel)?;
    Ok(None)
}

fn check(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    Ok(())
}

/// Metadata of `path`, which must be a regular file.
async fn regular_file(ft: &dyn FileTransfer, path: &str) -> Result<Metadata, String> {
    match ft.stat(path).await {
        Ok(Some(m)) if m.kind == EntryKind::File => Ok(m),
        Ok(Some(_)) => Err(format!("{path} is not a regular file")),
        Ok(None) => Err(format!("{path} does not exist any more")),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether the file still holds exactly `original`. Size and time are not
/// enough: SFTP times are whole seconds.
async fn unchanged(
    ft: &dyn FileTransfer,
    path: &str,
    original: &[u8],
    cancel: &CancellationToken,
) -> Result<bool, String> {
    check(cancel)?;
    let reader = ft.open_read(path).await.map_err(|e| e.to_string())?;
    let mut now = Vec::with_capacity(original.len() + 1);
    let mut reader = reader.take(original.len() as u64 + 1);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CANCELLED.into()),
        r = reader.read_to_end(&mut now) => r.map_err(|e| format!("read {path}: {e}"))?,
    };
    Ok(now == original)
}

/// Give `part` the owner and mode of the old file as far as the side allows,
/// and report what is different. The part is never open to more users than
/// the old file was.
async fn carry_over(
    ft: &dyn FileTransfer,
    part: &str,
    old: &Metadata,
    old_owner: Option<FileOwner>,
) -> Result<MetadataLoss, String> {
    let mut loss = MetadataLoss::default();
    // No POSIX permissions: a Windows disk, where a new file inherits the
    // folder's access list.
    let Some(old_mode) = old.mode else {
        if ft.path_style() == PathStyle::Posix {
            return Err("the host does not report the file's permissions".into());
        }
        return Ok(loss);
    };
    loss.hard_links = old_owner.and_then(|o| o.links).filter(|n| *n > 1);

    let ids = |o: &FileOwner| (o.uid, o.gid);
    let fresh = ft.owner(part).await.map_err(|e| e.to_string())?;
    if let (Some(want), Some(have)) = (old_owner, fresh) {
        if ids(&want) != ids(&have) && ft.set_owner(part, want.uid, want.gid).await.is_err() {
            // Only root gives files away, but a group one belongs to can be set.
            let _ = ft.set_owner(part, have.uid, want.gid).await;
        }
    }
    let now = ft.owner(part).await.map_err(|e| e.to_string())?;
    let same_user = matches!((old_owner, now), (Some(a), Some(b)) if a.uid == b.uid);
    let same_group = matches!((old_owner, now), (Some(a), Some(b)) if a.gid == b.gid);
    if !(same_user && same_group) {
        loss.owner = Some((old_owner, now));
    }
    let mut mode = old_mode;
    if !(same_user && same_group) {
        // Not for another user to run as.
        mode &= !0o6000;
    }
    if !same_group {
        // Another group gets no more than everybody had, and everybody, now
        // with the old group among them, no more than that group had.
        let both = (old_mode >> 3) & old_mode & 0o007;
        mode = (mode & !0o077) | (both << 3) | both;
    }
    if let Err(e) = ft.set_permissions(part, mode).await {
        tracing::warn!(path = %part, error = %e, "could not set permissions");
    }
    let got = regular_file(ft, part).await?.mode.unwrap_or(0);
    if got != old_mode {
        loss.mode = Some((old_mode, got));
    }
    Ok(loss)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::LocalFileTransfer;
    #[cfg(unix)]
    use crate::file_transfer::{DirEntry, TransferReader, TransferWriter};
    #[cfg(unix)]
    use filar_core::{CoreError, Result as CoreResult};
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::sync::Mutex;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("filar-replace-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&d).expect("temp dir");
            Dir(d)
        }
        fn file(&self, name: &str, content: &str) -> String {
            let p = self.0.join(name);
            std::fs::write(&p, content).expect("write");
            p.to_string_lossy().into_owned()
        }
        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&self.0)
                .expect("list")
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(p: impl AsRef<Path>) -> String {
        std::fs::read_to_string(p).expect("read")
    }

    fn what<'a>(path: &'a str, original: &'a str, content: &'a str) -> Replacement<'a> {
        Replacement {
            path,
            original: original.as_bytes(),
            content: content.as_bytes(),
            allow_changed: false,
            allow_metadata_loss: false,
        }
    }

    async fn run(ft: &dyn FileTransfer, w: Replacement<'_>) -> Result<ReplaceOutcome, ReplaceError> {
        replace_content(ft, w, &CancellationToken::new()).await
    }

    fn replaced(r: Result<ReplaceOutcome, ReplaceError>) -> String {
        match r {
            Ok(ReplaceOutcome::Replaced { path, leftovers }) => {
                assert!(leftovers.is_empty());
                path
            }
            other => panic!("not replaced: {other:?}"),
        }
    }

    /// The local disk with a side's faults and an owner table of its own.
    #[cfg(unix)]
    #[derive(Default)]
    struct Fake {
        inner: LocalFileTransfer,
        /// Owner of every file but the part; the part belongs to 1000:1000.
        owner: Option<FileOwner>,
        part_owner: Mutex<Option<(u32, u32)>>,
        /// Only the group can be changed, as for an ordinary user.
        group_only: bool,
        no_chown: bool,
        no_chmod: bool,
        fail_rename: bool,
        fail_write: bool,
        fail_remove: bool,
        /// Appended to the file when the part is created: someone else's edit.
        edit_meanwhile: Option<String>,
        /// Mode the file gets when the part is created.
        chmod_meanwhile: Option<u32>,
        /// Written to the part when it gets its permissions: another save.
        steal_part: Option<String>,
        cancel_on_write: Option<CancellationToken>,
        /// Modes the part had after each step.
        modes: Mutex<Vec<u32>>,
    }

    #[cfg(unix)]
    impl Fake {
        fn owned(uid: u32, gid: u32) -> Self {
            Fake {
                owner: Some(FileOwner {
                    uid,
                    gid,
                    links: Some(1),
                }),
                ..Default::default()
            }
        }
        async fn note_mode(&self, path: &str) {
            if let Ok(Some(m)) = self.inner.stat(path).await {
                self.modes.lock().expect("lock").extend(m.mode);
            }
        }
    }

    #[cfg(unix)]
    struct Broken;
    #[cfg(unix)]
    impl tokio::io::AsyncWrite for Broken {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::other("connection reset")))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl FileTransfer for Fake {
        fn path_style(&self) -> PathStyle {
            self.inner.path_style()
        }
        async fn home_dir(&self) -> CoreResult<String> {
            self.inner.home_dir().await
        }
        async fn list_dir(&self, path: &str) -> CoreResult<Vec<DirEntry>> {
            self.inner.list_dir(path).await
        }
        async fn stat(&self, path: &str) -> CoreResult<Option<Metadata>> {
            self.inner.stat(path).await
        }
        async fn open_read(&self, path: &str) -> CoreResult<TransferReader> {
            self.inner.open_read(path).await
        }
        async fn open_write(&self, path: &str) -> CoreResult<TransferWriter> {
            self.inner.open_write(path).await
        }
        async fn open_write_private(&self, path: &str) -> CoreResult<TransferWriter> {
            let w = self.inner.open_write_private(path).await?;
            self.note_mode(path).await;
            *self.part_owner.lock().expect("lock") = Some((1000, 1000));
            if let Some(s) = &self.edit_meanwhile {
                std::fs::write(path.trim_end_matches(PART_SUFFIX), s).expect("edit");
            }
            if let Some(m) = self.chmod_meanwhile {
                let file = path.trim_end_matches(PART_SUFFIX);
                self.inner.set_permissions(file, m).await?;
            }
            if let Some(c) = &self.cancel_on_write {
                c.cancel();
            }
            Ok(if self.fail_write { Box::new(Broken) } else { w })
        }
        async fn rename(&self, from: &str, to: &str) -> CoreResult<()> {
            if self.fail_rename {
                return Err(CoreError::Other("rename refused".into()));
            }
            self.inner.rename(from, to).await
        }
        async fn remove_file(&self, path: &str) -> CoreResult<()> {
            if self.fail_remove && self.part_owner.lock().expect("lock").is_some() {
                return Err(CoreError::Other("connection lost".into()));
            }
            self.inner.remove_file(path).await
        }
        async fn create_dir(&self, path: &str) -> CoreResult<()> {
            self.inner.create_dir(path).await
        }
        async fn set_permissions(&self, path: &str, mode: u32) -> CoreResult<()> {
            if self.no_chmod {
                return Err(CoreError::Other("chmod refused".into()));
            }
            self.inner.set_permissions(path, mode).await?;
            if let Some(s) = &self.steal_part {
                std::fs::write(path, s).expect("steal");
            }
            self.note_mode(path).await;
            Ok(())
        }
        async fn canonicalize(&self, path: &str) -> CoreResult<String> {
            self.inner.canonicalize(path).await
        }
        async fn owner(&self, path: &str) -> CoreResult<Option<FileOwner>> {
            if path.ends_with(PART_SUFFIX) {
                let ids = *self.part_owner.lock().expect("lock");
                return Ok(ids.map(|(uid, gid)| FileOwner {
                    uid,
                    gid,
                    links: Some(1),
                }));
            }
            Ok(self.owner)
        }
        async fn set_owner(&self, path: &str, uid: u32, gid: u32) -> CoreResult<()> {
            if self.no_chown || (self.group_only && uid != 1000) {
                return Err(CoreError::Other("chown refused".into()));
            }
            *self.part_owner.lock().expect("lock") = Some((uid, gid));
            self.note_mode(path).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn content_is_replaced_and_no_part_stays() {
        let d = Dir::new();
        let f = d.file("a.conf", "old");
        d.file("a.conf.filar-part", "left by a crash");
        let ft = LocalFileTransfer::new();
        replaced(run(&ft, what(&f, "old", "new")).await);
        assert_eq!(read(&f), "new");
        assert_eq!(d.names(), vec!["a.conf"]);
    }

    #[tokio::test]
    async fn a_change_by_someone_else_is_not_overwritten() {
        let d = Dir::new();
        // Same length: size alone would not tell.
        let f = d.file("f", "OLD");
        let ft = LocalFileTransfer::new();
        assert_eq!(run(&ft, what(&f, "old", "new")).await, Ok(ReplaceOutcome::Changed));
        assert_eq!(read(&f), "OLD");
        let allowed = Replacement {
            allow_changed: true,
            ..what(&f, "old", "new")
        };
        replaced(run(&ft, allowed).await);
        assert_eq!(read(&f), "new");
        assert_eq!(d.names(), vec!["f"]);
    }

    #[tokio::test]
    async fn a_removed_file_or_a_folder_in_its_place_is_an_error() {
        let d = Dir::new();
        let f = d.file("f", "old");
        std::fs::remove_file(&f).expect("rm");
        let ft = LocalFileTransfer::new();
        assert!(run(&ft, what(&f, "old", "new")).await.is_err());
        assert!(d.names().is_empty(), "nothing is created");
        std::fs::create_dir(&f).expect("mkdir");
        let e = run(&ft, what(&f, "old", "new")).await.expect_err("folder");
        assert!(e.error.contains("not a regular file"), "{e}");
        assert_eq!(d.names(), vec!["f"]);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        fn chmod(p: &str, mode: u32) {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).expect("chmod");
        }
        fn mode(p: &str) -> u32 {
            std::fs::metadata(p).expect("stat").permissions().mode() & 0o7777
        }

        #[tokio::test]
        async fn permissions_and_owner_stay() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o640);
            let before = std::fs::metadata(&f).expect("stat");
            replaced(run(&LocalFileTransfer::new(), what(&f, "old", "new")).await);
            let after = std::fs::metadata(&f).expect("stat");
            assert_eq!(mode(&f), 0o640);
            assert_eq!((before.uid(), before.gid()), (after.uid(), after.gid()));
        }

        /// Runs its real check only as root (a container, some CI).
        #[tokio::test]
        async fn root_gives_the_file_back_to_its_owner() {
            let d = Dir::new();
            let f = d.file("f", "old");
            if std::os::unix::fs::chown(&f, Some(33), Some(34)).is_err() {
                return;
            }
            chmod(&f, 0o600);
            replaced(run(&LocalFileTransfer::new(), what(&f, "old", "new")).await);
            let m = std::fs::metadata(&f).expect("stat");
            assert_eq!((m.uid(), m.gid(), mode(&f)), (33, 34, 0o600));
        }

        #[tokio::test]
        async fn a_link_stays_a_link_and_its_target_changes() {
            let d = Dir::new();
            let real = d.file("real", "old");
            std::fs::create_dir(d.0.join("sub")).expect("mkdir");
            let link = d.0.join("sub/link");
            symlink("../real", &link).expect("link");
            let path = link.to_string_lossy().into_owned();
            let written = replaced(run(&LocalFileTransfer::new(), what(&path, "old", "new")).await);
            assert!(written.ends_with("/real"), "{written}");
            assert_eq!(read(&real), "new");
            assert!(std::fs::symlink_metadata(&link).expect("lstat").is_symlink());
        }

        #[tokio::test]
        async fn hard_links_are_reported_before_they_part() {
            let d = Dir::new();
            let f = d.file("f", "old");
            std::fs::hard_link(&f, d.0.join("other")).expect("link");
            let ft = LocalFileTransfer::new();
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            assert_eq!(loss.hard_links, Some(2));
            assert_eq!(read(&f), "old");
            assert_eq!(d.names(), vec!["f", "other"]);
        }

        #[tokio::test]
        async fn a_lost_owner_is_reported_and_replaced_only_when_allowed() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o4754);
            let ft = Fake {
                no_chown: true,
                ..Fake::owned(33, 33)
            };
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            // No setuid for another user, no extra access for another group.
            assert_eq!(loss.mode, Some((0o4754, 0o744)));
            assert_eq!(
                loss.describe(),
                vec![
                    "owner 33:33 becomes 1000:1000",
                    "permissions 4754 become 0744"
                ]
            );
            assert_eq!((read(&f).as_str(), mode(&f)), ("old", 0o4754));
            assert_eq!(d.names(), vec!["f"]);

            let allowed = Replacement {
                allow_metadata_loss: true,
                ..what(&f, "old", "new")
            };
            replaced(run(&ft, allowed).await);
            assert_eq!((read(&f).as_str(), mode(&f)), ("new", 0o744));
        }

        #[tokio::test]
        async fn an_ordinary_user_keeps_at_least_the_group() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o660);
            let ft = Fake {
                group_only: true,
                ..Fake::owned(33, 50)
            };
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            assert_eq!(loss.describe(), vec!["owner 33:50 becomes 1000:50"]);
        }

        #[tokio::test]
        async fn refused_permissions_and_an_unknown_owner_are_reported() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o644);
            let ft = Fake {
                no_chmod: true,
                ..Fake::owned(1000, 1000)
            };
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            assert_eq!(loss.mode, Some((0o644, 0o600)));
            let ft = Fake::default();
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            assert!(loss.describe()[0].starts_with("owner unknown"));
        }

        #[tokio::test]
        async fn the_part_is_never_open_to_more_users() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o640);
            let ft = Fake::owned(33, 33);
            replaced(run(&ft, what(&f, "old", "new")).await);
            let modes = ft.modes.lock().expect("lock").clone();
            assert_eq!(modes, vec![0o600, 0o600, 0o640], "created, given away, opened");
        }

        #[tokio::test]
        async fn an_edit_during_the_write_is_noticed() {
            let d = Dir::new();
            let f = d.file("f", "old");
            let ft = Fake {
                edit_meanwhile: Some("theirs".into()),
                ..Fake::owned(1000, 1000)
            };
            assert_eq!(run(&ft, what(&f, "old", "new")).await, Ok(ReplaceOutcome::Changed));
            assert_eq!(read(&f), "theirs");
            assert_eq!(d.names(), vec!["f"]);
        }

        #[tokio::test]
        async fn permissions_tightened_during_the_write_are_kept() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o644);
            let ft = Fake {
                chmod_meanwhile: Some(0o600),
                ..Fake::owned(1000, 1000)
            };
            replaced(run(&ft, what(&f, "old", "new")).await);
            assert_eq!((read(&f).as_str(), mode(&f)), ("new", 0o600));
        }

        #[tokio::test]
        async fn somebody_elses_part_is_not_installed() {
            let d = Dir::new();
            let f = d.file("f", "old");
            let ft = Fake {
                steal_part: Some("theirs".into()),
                ..Fake::owned(1000, 1000)
            };
            let e = run(&ft, what(&f, "old", "new")).await.expect_err("stolen");
            assert!(e.error.contains("another save"), "{e}");
            assert_eq!(read(&f), "old");
        }

        #[tokio::test]
        async fn members_of_a_lost_group_get_no_more_than_before() {
            let d = Dir::new();
            let f = d.file("f", "old");
            chmod(&f, 0o604);
            let ft = Fake {
                no_chown: true,
                ..Fake::owned(1000, 50)
            };
            let Ok(ReplaceOutcome::WouldLose(loss)) = run(&ft, what(&f, "old", "new")).await else {
                panic!("must ask");
            };
            assert_eq!(loss.mode, Some((0o604, 0o600)));
        }

        #[tokio::test]
        async fn failures_and_cancellation_leave_the_old_file() {
            let d = Dir::new();
            let f = d.file("f", "old");
            for ft in [
                Fake {
                    fail_write: true,
                    ..Fake::owned(1000, 1000)
                },
                Fake {
                    fail_rename: true,
                    ..Fake::owned(1000, 1000)
                },
            ] {
                let e = run(&ft, what(&f, "old", "new")).await.expect_err("fails");
                assert!(e.leftovers.is_empty() && !e.cancelled, "{e}");
                assert!(!e.error.contains("new"), "no content in errors");
                assert_eq!((read(&f).as_str(), d.names().len()), ("old", 1));
            }
            let cancel = CancellationToken::new();
            let ft = Fake {
                cancel_on_write: Some(cancel.clone()),
                ..Fake::owned(1000, 1000)
            };
            let e = replace_content(&ft, what(&f, "old", "new"), &cancel)
                .await
                .expect_err("cancelled");
            assert!(e.cancelled);
            assert_eq!((read(&f).as_str(), d.names().len()), ("old", 1));
            // Cancelled before it began: not even a part file.
            let e = replace_content(&LocalFileTransfer::new(), what(&f, "old", "new"), &cancel)
                .await
                .expect_err("cancelled");
            assert!(e.cancelled);
        }

        #[tokio::test]
        async fn a_part_that_cannot_be_removed_is_named() {
            let d = Dir::new();
            let f = d.file("f", "old");
            let ft = Fake {
                fail_write: true,
                fail_remove: true,
                ..Fake::owned(1000, 1000)
            };
            let e = run(&ft, what(&f, "old", "new")).await.expect_err("fails");
            assert_eq!(e.leftovers.len(), 1);
            assert!(e.to_string().contains("f.filar-part"), "{e}");
            assert_eq!(read(&f), "old");
        }
    }

    #[test]
    fn debug_output_has_no_content() {
        let w = what("/f", "old-secret", "new-secret");
        assert!(!format!("{w:?}").contains("secret"));
    }
}
