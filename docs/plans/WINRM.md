# WinRM / PSRP для Filar

Дата исследования: 2026-12-04. Issue: #706. Это архитектурное решение для
вехи 3.4.0, а не реализация: production-код и публичный `CommandExecutor`
здесь не меняются.

## 1. Решение

**В #708 реализуем собственный `WinrmExecutor` в `filar-transport` за feature
`winrm`: HTTP(S) + WSMan + PSRP, с одним персистентным PowerShell
RunspacePool на executor.** Существующие Rust-проекты используем как
протоколные референсы и источники тестовых векторов, но сейчас не добавляем
их как зависимости.

Причины:

- `winrm-rs` лучше всех покрывает WSMan, аутентификацию, Receive и TLS, но все
  актуальные опубликованные версии требуют Rust новее проектного MSRV 1.85
  (3.0.0 — 1.100, 2.1.0 — 1.99, линейки 1.2–2.0 — 1.98). Его Shell reuse не
  является персистентным PowerShell runspace; полного PSRP-кодека там нет.
- Devolutions IronPosh содержит наиболее полный Rust PSRP-стек, включая
  RunspacePool, pipeline, fragmentation, host calls и cancel, но на момент
  исследования не опубликован на crates.io и явно помечен авторами как
  незрелый, с API, который может меняться без предупреждения.
- `rust-winrm-client` — CLI над `librust-winrm`; оба GPL-3.0-or-later.
  Kerberos в библиотеке фактически возвращает «не поддерживается», нет
  PSRP/runspace, streaming и полноценной отмены. Для MIT-проекта это не
  подходящая библиотечная основа.
- Запуск обычной WinRS/cmd-команды и последующее «включение PSRP для потоков»
  невозможны: PSRP — отдельный stateful протокол поверх WSMan. RunspacePool,
  pipeline, сообщения PSRP, CLIXML и fragmentation нужны с самого создания
  сеанса.

Поэтому выбранный «гибрид» означает **слоистую реализацию внутри одного
executor**, а не соединение несовместимых режимов:

```text
CommandExecutor (существующий публичный трейт, без изменений)
                         │
                   WinrmExecutor
          состояние сеанса, cwd, timeout, cancel
                         │
              PSRP RunspacePool (min=max=1)
       pipeline / messages / CLIXML / fragmentation
                         │
        WSMan Create / Send / Receive / Signal / Delete
                         │
       HTTP 5985 или HTTPS 5986, auth, message encryption,
            обязательная проверка TLS для HTTPS
```

Решение можно пересмотреть без изменения `CommandExecutor`, если появится
стабильный опубликованный PSRP-клиент с совместимым MSRV, подходящей
лицензией, независимым cancel и проверяемым TLS. До этого прятать незрелый
git-зависимый стек за нашим трейтом не уменьшает риск, а лишь переносит его в
чужой нестабильный API.

## 2. Что проверено

Проводился source review, а не прогон против реальной Windows-машины.
Проверены опубликованные манифесты crates.io, исходники `winrm-rs` 3.0.0
(`626c38319688b6ea3eedffbb1ecf98c3ca0a5bdc`), IronPosh
(`e966351327858b93f56af670b4a73ea6c224b785`),
`rust-winrm-client` 0.1.2 и `librust-winrm` 0.1.1. Совместимость с Windows
ниже основана на документации Microsoft; реальная матрица — обязательная
ручная проверка #708.

| Вариант | Auth | Output / exit | Cancel / timeout / TLS | Runspace и вывод |
|---|---|---|---|---|
| `winrm-rs` 3.0.0 | NTLMv2, Basic, Kerberos, certificate; CredSSP experimental | Раздельные stdout/stderr и exit; Receive polling | Низкоуровневый Signal есть; высокоуровневый cancel future сам по себе Signal не шлёт. Timeouts и строгий TLS/pinning есть | WSMan Shell reuse есть; `open_psrp_shell` лишь создаёт custom shell, полного PSRP/runspace нет. MSRV не подходит |
| IronPosh | Basic, NTLM, Kerberos через SSPI; CredSSP в проверенном клиенте не найден | PSRP output/error/state и остальные потоки; это не автоматически exit native-процесса | `kill_pipeline`, disconnect/reconnect есть; TLS допускает небезопасные флаги, поэтому обёртка всё равно нужна | Полный нужный протокол есть, но нет стабильного release/crates.io и авторы не рекомендуют production |
| `rust-winrm-client` + `librust-winrm` | NTLM, Basic; Kerberos — заглушка; CredSSP нет | Накопленные stdout/stderr и exit | Нет требуемых streaming/cancel/runspace; CLI предлагает skip certificate validation | Не покрывает контракт; GPL и CLI-ориентированность |
| Собственный WSMan+PSRP | Реализуем NTLMv2, Kerberos, Basic over HTTPS; CredSSP не принимаем | Полный контроль отображения PSRP в `CommandResult`/`StreamEvent` | Можем гарантировать Signal вне execution lock, дедлайны и обязательный TLS | Единственный вариант, который сейчас одновременно даёт нужный stateful контракт, MSRV и лицензионную чистоту; цена — протокольная сложность |

Вывод из таблицы не «в экосистеме ничего нет», а «готовой зависимости,
которую можно ответственно поставить в Filar сейчас, нет». IronPosh и
`winrm-rs` важны как свежие референсы; любое заимствование их MIT/Apache-кода
в будущем PR требует сохранить notices и отдельно проверить MSRV и происхождение.

## 3. Windows Server 2016+ и Windows 10/11

WinRM встроен в поддерживаемые Windows, поэтому на удалённой машине Filar
ничего не устанавливает. Базовый транспорт должен использовать встроенную
Windows PowerShell 5.1 session configuration `Microsoft.PowerShell` с resource
URI `http://schemas.microsoft.com/powershell/Microsoft.PowerShell`; наличие
`pwsh` / PowerShell 7 предполагать нельзя.

| Цель | Что поддерживаем | Что нельзя считать настроенным |
|---|---|---|
| Windows Server 2016+ | WSMan/PSRP, HTTP 5985; HTTPS 5986 после создания listener; Negotiate (NTLM/Kerberos) по умолчанию | PowerShell remoting обычно включён на Server, но политика может его отключить. HTTPS listener и сертификат по умолчанию не гарантированы |
| Windows 10/11 | Тот же WSMan/PSRP после административного `Enable-PSRemoting`, запущенного в Windows PowerShell 5.1; HTTP 5985 и HTTPS 5986 | На клиентских SKU remoting не включён по умолчанию. Firewall/network profile и права пользователя могут запрещать подключение |

`winrm quickconfig` не является эквивалентом `Enable-PSRemoting`: он настраивает
сервис/listener/firewall, но не гарантирует включение PowerShell session
configuration. Если endpoint выключен, требуется `Enable-PSRemoting` именно в
Windows PowerShell 5.1 (или отдельное включение этой session configuration);
одного доступного WSMan listener для PSRP недостаточно.

Общие факты по конфигурации Microsoft:

- URL prefix по умолчанию — `wsman`; порты — HTTP 5985 и HTTPS 5986.
- Сервис по умолчанию разрешает Kerberos и Negotiate; Basic, CredSSP и
  certificate authentication выключены. `AllowUnencrypted=false`.
- HTTPS требует Server Authentication certificate, доверенную цепочку и
  совпадение имени хоста. Filar не будет предлагать `SkipCACheck`,
  `SkipCNCheck` или «accept any certificate».
- `TrustedHosts` не аутентифицирует сервер и не заменяет TLS/pinning. Мы не
  просим пользователя добавлять `*` и не меняем WinRM-политику удалёнки.
- Дефолтный `MaxEnvelopeSizekb=150` и operation timeout 60 секунд означают,
  что большие PSRP-сообщения и долгий Receive нельзя обрабатывать как один
  неограниченный HTTP-запрос.
- Тестируем оба транспорта: NTLM/Kerberos по HTTP с шифрованием сообщений и
  NTLM/Kerberos/Basic по HTTPS с проверкой сертификата. Basic по HTTP —
  ошибка конфигурации.

CredSSP не входит в #707 и остаётся отклонённым: он передаёт делегируемые
учётные данные удалённому серверу, повышая последствия компрометации цели.
Включать его ради double-hop без отдельного security design нельзя.

## 4. Аутентификация и защита соединения

| Механизм | Решение для #707/#708 | Условия и ограничения |
|---|---|---|
| NTLMv2 / Negotiate | Основной сценарий для local account и workgroup | По HTTP обязательны integrity/confidentiality сообщений поверх NTLM session security; простой SOAP с паролем/challenge-response без sealing недопустим. Sealing не аутентифицирует сервер (см. предупреждение ниже). По HTTPS проверяем сертификат, используем channel binding там, где его даёт выбранный SSPI/NTLM backend |
| Kerberos | Основной сценарий для домена | Нужны корректные SPN `HTTP/<host>`, DNS и ticket cache/keytab через существующий секретный/backend API. Не сваливаться молча на NTLM, если выбран `kerberos`; ошибка должна называть SPN/этап без раскрытия секретов |
| Basic | Поддерживаем только для совместимости | Только HTTPS + успешная проверка сертификата. Пароль приходит из `SecretProvider`, не из значения в TOML. Нужно явно документировать, что сервисный Basic по умолчанию выключен |
| CredSSP | Не поддерживаем | Риск делегирования; не добавлять скрытый feature flag |

**NTLM over HTTP не доказывает identity сервера.** Message sealing защищает
содержимое после handshake, но атакующий с доступом к domain machine account
может выдать себя за цель. Когда требуется аутентичность сервера, используем
Kerberos либо NTLM по verified HTTPS. Выбор `auth=ntlm` + `transport=http`
должен быть осознанным: #707 документирует этот риск, а #711 перед первым
подключением показывает предупреждение и требует подтверждения. Молча
считать HTTP+NTLM взаимной аутентификацией или заменять её `TrustedHosts`
запрещено.

Пароли, ticket material и ответы `SecretProvider` не попадают в `Debug`,
сериализацию конфигурации, trace SOAP, URL или ошибки аутентификации. Для
HTTPS разрешены системные корни и `ca_file` из #707; pinned CA/сертификат
настраивается явно. Проверка hostname и цепочки обязательна во всех режимах.

## 5. Отображение существующего `CommandExecutor`

### 5.1. Создание и персистентность

`WinrmExecutor` лениво устанавливает соединение при первом вызове и создаёт
PSRP RunspacePool с `MinRunspaces = MaxRunspaces = 1`. Один pool гарантирует,
что последовательные pipeline видят один SessionState: переменные, функции,
импортированные модули и location сохраняются. В пределах pool одновременно
выполняется один pipeline; параллельный `run`/`run_streaming` отклоняется
понятной ошибкой «команда уже выполняется», а не ставится в скрытую очередь.

Начальная настройка runspace: `-NoProfile`-эквивалент через creation options,
non-interactive host, UTF-8 для текстового интерфейса и
`$ProgressPreference = 'SilentlyContinue'`. Профили пользователя не
загружаем: они делают запуск непредсказуемым и могут ждать ввода.

### 5.2. `run`

1. Убедиться, что pool открыт и нет активного pipeline.
2. Создать pipeline для пользовательской команды и обёртки результата.
3. Запустить единый receive loop; накапливать stdout/stderr с тем же лимитом
   вывода, что и остальные executors.
4. Дождаться одновременно конца PSRP pipeline и финального WSMan Receive.
   `CommandState/Done` отличается от конца отдельного stream; после финального
   вывода отправляется Terminate/очистка по правилам WSMan.
5. Вернуть `CommandResult { stdout, stderr, exit_code, duration, cwd }`.
   Ненулевой exit — результат команды, а не автоматически transport `Err`.

PSRP переносит PowerShell objects/records, а не два POSIX byte stream.
Поэтому текстовый контракт определяется явно:

- success/output records форматируются в строки (`Out-String -Stream` либо
  эквивалентная обёртка) и идут в stdout;
- error records идут в stderr, включая CLIXML-декодирование; native stderr,
  который PowerShell remoting превратил в ErrorRecord, тоже остаётся stderr;
- warning/debug/verbose/information получают консистентное текстовое
  представление в stderr с категорией; progress подавлен. Мы не обещаем
  байтовую идентичность локальному процессу;
- `PIPELINE_STATE=Completed` означает лишь завершение PowerShell pipeline.
  Для `exit_code` обёртка атомарно сохраняет `$?` и `$LASTEXITCODE` сразу
  после пользовательской команды и возвращает отдельный служебный record с
  случайным invocation id. Его нельзя искать как обычную подстроку в выводе;
- интерактивные host calls (`Read-Host`, prompt, credential UI) не ждут вечно:
  в non-interactive режиме возвращается явная ошибка и pipeline отменяется.

Обёртка не должна ловить и превращать terminating error в успешный exit.
Семантика `$?`/`$LASTEXITCODE` должна совпадать с существующим Windows
`LocalExecutor`; чистый успешный cmdlet без native exit даёт 0, завершившийся
native-процесс — его код.

### 5.3. `run_streaming`

Используется тот же PSRP pipeline и receive loop, а не `run()` после
завершения. Метод быстро возвращает bounded `mpsc::Receiver<StreamEvent>`;
фоновая задача отправляет `Stdout`/`Stderr` по мере прихода Receive и ровно
один финальный `Exit`, затем закрывает канал.

- Один outstanding Receive на shell; параллельный Signal разрешён.
- Медленный потребитель не создаёт неограниченную память: применяются
  backpressure и лимит накопленного/ожидающего вывода.
- Ошибка протокола/сети не может превратиться в `Exit(Some(0))`. При
  неизвестном исходе — `Exit(None)`/закрытие по общему error-path executor;
  диагностика обязана остаться в результате вызова или событии транспорта.
- Повторный вызов команды для «догнать поток» запрещён: это дублирует побочные
  эффекты.

### 5.4. `set_cwd` / `current_cwd`

`set_cwd` выполняется только между pipeline через
`Set-Location -LiteralPath`; аргумент передаётся как данные/корректно
экранированный PowerShell literal, не конкатенируется как исполняемый код.
Разрешён filesystem provider и абсолютный Windows path; после смены
проверяется `(Get-Location -PSProvider FileSystem).ProviderPath`. POSIX-only
`is_safe_cwd` нельзя переиспользовать без Windows-правил (drive, UNC,
разделители, reserved/device paths).

Кэш cwd обновляется только после подтверждения сервера. После каждой команды
финальный служебный record также возвращает фактический cwd: пользовательская
команда могла выполнить `Set-Location`. `current_cwd` возвращает последний
подтверждённый путь, не выдумывая локальное значение после обрыва. Если pool
пересоздан, cwd восстанавливается явным `Set-Location`; ошибка восстановления
видна пользователю.

### 5.5. `cancel`

Активные `runspace_pool_id`, `pipeline_id`/`command_id` и поколение соединения
хранятся отдельно от execution state. `cancel()`:

1. делает короткий snapshot активного поколения;
2. **не ждёт mutex, удерживаемый выполняющейся командой или Receive**;
3. отправляет PSRP Stop/WSMan Signal на независимом HTTP-запросе с малым
   дедлайном;
4. дожидается терминального состояния в пределах cancel grace; после этого
   освобождает/пересоздаёт повреждённый pool.

Drop future без Signal не считается отменой. Гонка «команда завершилась —
cancel отправлен» допустима и не должна отменить следующую команду: Signal
всегда привязан к invocation/generation id. Ошибка Signal не скрывается;
локально не выдаётся успешный результат.

### 5.6. Timeout

Отдельно ограничиваются connect/TLS/auth, создание pool, каждый WSMan request
и общий `timeout_secs` команды. Пустой Receive с серверным operation timeout —
нормальный повод продолжить polling, а не завершить команду. Общий дедлайн
инициирует тот же cancel path и возвращает timeout с указанием цели; лимит
вывода тоже сначала пытается остановить удалённый pipeline.

### 5.7. Reconnect без изменения трейта

Публичный метод `reconnect` в `CommandExecutor` **не добавляется**. Это
внутреннее состояние `WinrmExecutor` и событие транспорта для UI (#711).

- До dispatch разрешено одно переподключение: создать pool заново, повторить
  инициализацию и восстановить подтверждённый cwd. Событие явно сообщает, что
  переменные/functions/session state потеряны, если это новый pool.
- Если обрыв произошёл после Create pipeline или невозможно доказать, что
  сервер не принял команду, результат **indeterminate**. Команда не
  повторяется автоматически. Ошибка должна сказать, что удалённая команда
  могла выполниться.
- PSRP disconnected-session reconnect рассматривается только как поздняя
  оптимизация после отдельных тестов. Он не обещан для первой версии и не
  смешивается с созданием нового pool: только настоящий reconnect к тому же
  pool сохраняет SessionState.
- Следующая новая команда после indeterminate failure может установить новый
  сеанс, но пользователь должен увидеть потерю state; старый активный
  generation не может её отменить или завершить.

## 6. Протокольные границы реализации

Внутри `transport/winrm` ответственность разделяется, чтобы не размазать SOAP
и PowerShell по executor:

1. **HTTP/auth:** endpoint, connect/operation deadlines, NTLM/Kerberos/Basic,
   session security, TLS roots/hostname/pinning, отсутствие секретов в логах.
2. **WSMan:** корректные action/resource URI, selectors, MessageID,
   `MaxEnvelopeSize`, Create/Send/Receive/Signal/Delete, SOAP faults, повтор
   Receive после пустого operation-timeout fault.
3. **PSRP:** session capability, INIT_RUNSPACEPOOL, CREATE_PIPELINE,
   fragmentation/reassembly по object id и fragment id, message types,
   RunspacePool/Pipeline state, error/output/host records.
4. **PowerShell adapter:** non-interactive invocation, сериализация/CLIXML,
   текстовое форматирование, exit/cwd status record, лимиты вывода.
5. **`WinrmExecutor`:** lifecycle, один активный invocation, streaming,
   cancellation, reconnect и преобразование ошибок за существующим трейтом.

WSMan retry допустим только для idempotent protocol steps и доказанно
неотправленного запроса. HTTP client retry не должен молча повторять Create
pipeline. Любой reconnect проходит через generation token, чтобы ответ старого
соединения не изменил новый pool.

## 7. Риски и обязательные проверки #708

| Риск | Сдерживание / тест |
|---|---|
| Объём собственной реализации PSRP | Сначала узкий вертикальный срез: open pool → command → fragmented output/error → exit → Signal/Delete; не строить интерактивный терминал и generic object API |
| Ошибки fragmentation/CLIXML | Golden messages из спецификации и референсов; fuzz decoder на truncation, duplicate/out-of-order fragments, invalid UTF-8/XML, oversize message; лимиты до аллокации |
| NTLM/Kerberos sealing и channel binding | Не писать криптографию вручную; выбрать поддерживаемый SSPI/Kerberos backend после проверки Rust 1.85. Mock handshake + реальные domain/workgroup ручные сценарии; нет sealing — нет HTTP-режима |
| stdout/stderr PowerShell не равны POSIX | Тесты success record, non-terminating/terminating ErrorRecord, native stderr, warning/verbose; документированное текстовое отображение вместо ложного обещания byte parity |
| Pipeline Completed ошибочно принят за exit 0 | Отдельный status record с `$?`/`$LASTEXITCODE`; тесты `exit 7`, failing cmdlet, `throw`, пользовательский вывод, похожий на marker |
| Cancel блокируется на Receive | Mock-сервер задерживает Receive; `cancel()` обязан завершиться и послать Signal без execution lock. Race-тест cancel/next generation |
| Обрыв сети дублирует запись | Тест обрыва до dispatch (один reconnect) и после Create (нет повтора, indeterminate); отдельно потеря pool и честное сообщение о state |
| Бесконечный Receive/память | Дедлайны, лимит envelope/fragments/stdout/stderr, bounded channel, backpressure, очистка pool на всех путях |
| Небезопасный TLS | Неверный CA, hostname mismatch, self-signed без pin, Basic over HTTP — отказ до отправки credentials; положительный тест с `ca_file` |
| Различия Windows/PowerShell | `#[ignore]` matrix: Server 2016/2019/2022/2025 и Windows 10/11, где доступно; HTTP/HTTPS, NTLM/Kerberos/Basic, переменные и cwd между командами, streaming, cancel, timeout, reconnect |

Для unit-тестов не нужен Docker: mock WSMan/HTTP-сервер поднимается в тесте.
Реальная Windows-матрица остаётся ручной и перечисляется в PR #708; source
review в #706 не выдаётся за неё. Секреты реальной цели не записываются в
тестовые fixture, issue или PR.

## 8. Отклонённые варианты

- **Прямая зависимость `winrm-rs`:** несовместимый MSRV; всё равно нужен PSRP.
  Повышать MSRV всего Filar ради исследования транспорта нельзя.
- **Git dependency IronPosh:** незрелость и нестабильный API прямо заявлены
  upstream; отсутствие опубликованных crates делает воспроизводимость и
  безопасность обновлений хуже. Его unsafe-TLS флаги не попадут в наш конфиг.
- **GPL `rust-winrm-client`/`librust-winrm`:** лицензия и пробелы в функциях;
  CLI-обёртка не даёт нужной изоляции за async trait.
- **WinRS/cmd `CreateShell` + `powershell.exe` на каждую команду:** нет общего
  SessionState. Shell reuse и env vars процесса не заменяют RunspacePool;
  `set_cwd` между процессами пришлось бы имитировать и легко солгать промпту.
- **«WSMan для запуска, PSRP только для стримов»:** протоколно некорректно.
  PSRP output появляется внутри созданного RunspacePool/pipeline, а не
  прикрепляется к произвольному cmd process задним числом.
- **Внешний `pwsh`, Python/pywinrm или WinRM-агент на цели:** добавляет
  локальный runtime либо нарушает zero-install и усложняет cancel/секреты.
  Windows OpenSSH тоже не является встроенным включённым WinRM-заменителем.
- **CredSSP по умолчанию или незаметный fallback Kerberos→NTLM:** меняет
  security boundary без ведома пользователя.
- **`accept_invalid_certs`, Basic over HTTP, `TrustedHosts=*`:** прямо
  противоречат #707 и инвариантам секретов/аутентичности.
- **Автоматический retry in-flight команды:** может повторить деструктивную
  операцию. Reconnect не означает право выполнить команду ещё раз.
- **Изменение `CommandExecutor` ради reconnect или PSRP object streams:**
  специфика транспорта протекла бы в агента и нарушила изоляцию. Текущих
  методов достаточно; ограничение ошибок после начала streaming фиксируем и
  тестируем, а публичный контракт меняем только отдельным согласованием.

## 9. Порядок следующих issues вехи 3.4.0

1. **#707 — конфигурация `[[winrm_targets]]`.** Типы, общие имена/tags,
   SecretProvider, transport/auth/port/timeout, `ca_file`, строгая валидация
   Basic+HTTPS и отсутствие insecure TLS. Сериализация/`Debug` без секретов;
   `ENGINE_API.md`. Production executor ещё не подключается.
2. **#708 — `WinrmExecutor`.** Реализовать слои и контракт разделов 4–7.
   NTLMv2/Kerberos/Basic согласно конфигу, RunspacePool=1, stdout/stderr/exit,
   streaming, cancel, timeout, cwd и одно безопасное переподключение. Mock
   tests + ручная Windows matrix; `ENGINE_API.md` только для реально новых
   публичных типов. Это главный протокольный риск вехи.
3. **#709 — PowerShell read-only allowlist.** Только после появления реального
   синтаксиса и executor. Консервативный parser составных команд, aliases и
   запрет побочных .NET/редиректов; выбор по виду цели. Не ослаблять существующий
   POSIX allowlist.
4. **#710 — промпт и OS probe.** Описывать фактическую персистентность pool,
   потерю state после нового pool, PowerShell 5.1/encoding/права. Windows OS
   probe через транспорт/`$PSVersionTable`; eval-smoke ≥90%. Defaults из #706
   уже записаны в `PLATFORM_NOTES`; сюда добавляются только новые расхождения,
   обнаруженные при реальном прогоне.
5. **#711 — вкладка WinRM.** Общий путь launcher/Ctrl+O/`--target`, политики,
   подтверждения, аудит/rating, reconnect/state notice и session restore.
   Ctrl+T/Ctrl+G — честные отказы, потому что PSRP command channel не является
   интерактивным TTY или файловым протоколом. Ручной DoD против Windows цели.

Зависимость линейная: #707 задаёт безопасный конфиг, #708 доказывает реальное
поведение executor, #709/#710 опираются на него, #711 последним expose'ит
транспорт пользователю. До мержа и согласования этого плана #708 не начинается.

## 10. Источники

Официальная документация Microsoft (проверена 2026-12-04):

- [Installation and configuration for Windows Remote Management](https://learn.microsoft.com/en-us/windows/win32/winrm/installation-and-configuration-for-windows-remote-management) — listeners, 5985/5986, `wsman`, defaults auth/encryption, envelope и timeouts.
- [Enable-PSRemoting](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/enable-psremoting?view=powershell-7.5) — Server/client defaults, listener/firewall и endpoint configurations.
- [Configure WinRM for HTTPS](https://learn.microsoft.com/en-us/troubleshoot/windows-client/system-management-components/configure-winrm-for-https) — сертификат, hostname, Server Authentication и HTTPS listener.
- [New-PSSession](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/new-pssession?view=powershell-7.5) — persistent shared state, auth methods, риск CredSSP, HTTP/HTTPS ports.
- [about_Preference_Variables](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_preference_variables?view=powershell-5.1) — default `$PSSessionConfigurationName` и resource URI `Microsoft.PowerShell`.
- [Security considerations for PowerShell Remoting using WinRM](https://learn.microsoft.com/en-us/powershell/scripting/security/remoting/winrm-security?view=powershell-7.5) — server identity Kerberos/NTLM/HTTPS, message encryption и риск NTLM over HTTP.
- [MS-PSRP: PowerShell Remoting Protocol Message](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-psrp/497ac440-89fb-4cb3-9cc1-3434c1aa74c3) и [полная спецификация PDF](https://winprotocoldoc.z19.web.core.windows.net/MS-PSRP/%5BMS-PSRP%5D.pdf) — RunspacePool, pipeline, messages, Signal, fragmentation и host calls.
- [MS-WSMV: Receive](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-wsmv/50cc2c38-e094-4d59-aec2-39e09f314862) — Receive polling, `CommandState/Done`, stream end и финальный Terminate.

Проверенные реализации и метаданные:

- [`winrm-rs`](https://github.com/muchiny/winrm-rs), [crates.io](https://crates.io/crates/winrm-rs) — WSMan/auth/TLS/Shell API и MSRV.
- [Devolutions IronPosh](https://github.com/Devolutions/ironPosh) — PSRP/RunspacePool/pipeline/reconnect и предупреждение о зрелости.
- [`rust-winrm-client`](https://github.com/oktay454/rust-winrm-client) и [`librust-winrm`](https://github.com/oktay454/librust-winrm) — фактический объём функций и лицензии.
- Локальные инварианты: `AGENTS.md`, `crates/transport/src/lib.rs`,
  `crates/transport/src/local.rs`, `crates/transport/src/cwd.rs` и тела #707–711.
