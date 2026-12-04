//! One-shot per-user scheduled tasks: the only way this product can run
//! something *after* the process asking for it has gone.
//!
//! Two callers need that. The orphan self-clean has to delete the directory it
//! is executing from, and the self-updater has to survive the Store force-closing
//! the package in order to bring it back. Both were impossible with a detached
//! child: when the triggering process is itself inside a job object (WSL interop
//! is the case that exposed this) the whole tree is killed the moment the
//! launching command returns, and `CREATE_BREAKAWAY_FROM_JOB` does not even
//! spawn, because the job forbids breakaway. The Task Scheduler service starts
//! the script in its own session, outside any job we are in, so it always
//! survives.
//!
//! The shape is fixed and deliberately small:
//!
//! * a caller-owned task name per attempt, so concurrent updater attempts never
//!   overwrite a batch file another `cmd.exe` may already be executing;
//! * `/tr` is a **bare quoted path** to a `.cmd` in `%LOCALAPPDATA%\Temp` and
//!   never an embedded command line, so `schtasks`' own quoting rules cannot
//!   bite;
//! * the task is created with a backstop trigger one minute out *and* run
//!   immediately, so a machine that goes down before the script runs still
//!   cleans up at the trigger;
//! * every literal that reaches a command line is checked by
//!   [`is_safe_task_literal`] first.
//!
//! Everything here is best-effort and silent: a Task Scheduler that is absent or
//! refuses is a `None`, never a panic and never a message.

#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;

/// `CREATE_NO_WINDOW`: no console flash for the `schtasks` children.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Whether `value` may be pasted into a `schtasks` argument or into the body of
/// the batch file a task runs.
///
/// The allowed set is ASCII letters, digits and `. _ - !` — enough for a task
/// name, a package family name, an `AppId` and a dotted version, and nothing
/// else. Everything with meaning to `cmd.exe` or to PowerShell is therefore
/// excluded by construction: no space, no quote, no `%`, no `&`, `|`, `^`, `<`,
/// `>`, `$`, `` ` ``, `(`, `)`, `;`, `,`, backslash or forward slash. Empty is
/// not safe either — an empty `/tn` is a `schtasks` syntax error, and an empty
/// literal spliced into a script silently changes what the script means.
#[must_use]
pub fn is_safe_task_literal(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'!'))
}

/// `HH:MM` one minute after `hour:minute`, wrapping at midnight — the `/st`
/// value for the backstop trigger.
///
/// One minute rather than zero because `schtasks` refuses a start time that has
/// already passed; wrapping rather than clamping because `24:00` is not a time
/// `schtasks` accepts.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn task_start_time(hour: u32, minute: u32) -> String {
    let next = (hour * 60 + minute + 1) % (24 * 60);
    format!("{:02}:{:02}", next / 60, next % 60)
}

/// The locale-independent `StartBoundary` used in a Task Scheduler XML
/// definition. Unlike `/st`, this carries the date as well as the time.
#[must_use]
pub fn task_start_boundary(year: u16, month: u16, day: u16, hour: u16, minute: u16) -> String {
    fn leap(year: u16) -> bool {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    }
    fn days(year: u16, month: u16) -> u16 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap(year) => 29,
            2 => 28,
            _ => 0,
        }
    }
    let (mut year, mut month, mut day, mut hour, mut minute) = (year, month, day, hour, minute + 1);
    if minute == 60 {
        minute = 0;
        hour += 1;
    }
    if hour == 24 {
        hour = 0;
        day += 1;
    }
    if day > days(year, month) {
        day = 1;
        month += 1;
    }
    if month == 13 {
        month = 1;
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[must_use]
pub fn task_xml(script_path: &str, start_boundary: &str) -> String {
    task_xml_with_arguments(script_path, None, start_boundary)
}

/// The same definition with an optional `<Arguments>` element.
///
/// Stage A of issue #137. The watchdog is a generated batch file today, which
/// can never carry a signature and whose whole safety model is textual — the
/// "no `%`, no quote" rule plus a literal allow-list. A task can just as well
/// exec a signed binary with argv, which `CreateProcess` delivers and no shell
/// parses. This is the XML half, with no caller changes: `task_xml` still
/// produces byte-identical output, so the existing goldens hold.
///
/// Arguments are XML-escaped like every other spliced value. That is the only
/// escaping they need, because the Task Scheduler hands the string to
/// `CreateProcess` rather than to a command interpreter.
#[must_use]
pub fn task_xml_with_arguments(
    command: &str,
    arguments: Option<&str>,
    start_boundary: &str,
) -> String {
    let action = match arguments {
        Some(arguments) => format!(
            "<Exec><Command>{}</Command><Arguments>{}</Arguments></Exec>",
            xml_escape(command),
            xml_escape(arguments)
        ),
        None => format!("<Exec><Command>{}</Command></Exec>", xml_escape(command)),
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n  <Triggers><TimeTrigger><StartBoundary>{}</StartBoundary><Enabled>true</Enabled></TimeTrigger></Triggers>\r\n  <Principals><Principal id=\"Author\"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\r\n  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>PT1H</ExecutionTimeLimit></Settings>\r\n  <Actions Context=\"Author\">{action}</Actions>\r\n</Task>\r\n",
        xml_escape(start_boundary),
    )
}

#[must_use]
pub fn task_xml_args(task_name: &str, xml_path: &str) -> Vec<String> {
    vec![
        "/create".to_string(),
        "/tn".to_string(),
        task_name.to_string(),
        "/xml".to_string(),
        xml_path.to_string(),
        "/f".to_string(),
    ]
}

/// The `schtasks /create` argument vector. `/tr` is a bare quoted script path —
/// no embedded command line — so `schtasks`' own quoting rules cannot bite.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn task_args(task_name: &str, script_path: &str, start_time: &str) -> Vec<String> {
    vec![
        "/create".to_string(),
        "/tn".to_string(),
        task_name.to_string(),
        "/sc".to_string(),
        "once".to_string(),
        "/st".to_string(),
        start_time.to_string(),
        "/f".to_string(),
        "/tr".to_string(),
        script_path.to_string(),
    ]
}

/// A one-shot task: a fixed name, and the batch file it runs.
///
/// The script is expected to remove the task and itself once its work is done
/// (`schtasks /delete` then `del "%~f0"`); [`delete_task`] is the inverse for
/// the case where it never got the chance.
pub struct OneShotTask {
    /// Task name, and the stem of the `.cmd`/`.xml` pair written into
    /// `%LOCALAPPDATA%\Temp`.
    /// Must satisfy [`is_safe_task_literal`].
    pub name: String,
    /// The batch file body, CRLF-terminated as `cmd.exe` expects.
    pub script: String,
}

impl OneShotTask {
    #[must_use]
    pub fn new(name: &str, script: String) -> Self {
        Self {
            name: name.to_string(),
            script,
        }
    }
}

/// The `.cmd` a task of this name runs, or `None` when `%LOCALAPPDATA%` is
/// unset or the name is not a safe literal.
#[cfg(windows)]
pub(crate) fn script_path(name: &str) -> Option<PathBuf> {
    if !is_safe_task_literal(name) {
        return None;
    }
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local_app_data)
            .join("Temp")
            .join(format!("{name}.cmd")),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskLaunch {
    NotStarted,
    Started,
    /// Admission was not acknowledged or cancellation did not prove the task
    /// gone. Its delayed trigger or work already admitted can still run.
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskRegistration {
    NotRegistered,
    Registered,
    /// The creation command started, but could not attest its result.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskRun {
    Started,
    /// The request process never started; only the backstop can still run.
    Refused,
    /// The request process started, but did not attest successful admission.
    Unknown,
}

fn launch_registered_task(
    register: impl FnOnce() -> TaskRegistration,
    run: impl FnOnce() -> TaskRun,
) -> TaskLaunch {
    match register() {
        TaskRegistration::NotRegistered => return TaskLaunch::NotStarted,
        TaskRegistration::Unknown => return TaskLaunch::Pending,
        TaskRegistration::Registered => {}
    }
    match run() {
        TaskRun::Started => TaskLaunch::Started,
        TaskRun::Refused | TaskRun::Unknown => {
            // Removing the definition does not prove admitted work stopped;
            // registration already queued the backstop, even if /run could
            // not be submitted. Keep that work and its ownership.
            TaskLaunch::Pending
        }
    }
}

/// Writes the script, registers the task and fires it immediately.
///
/// `None` only when no runnable task remains, so the caller can fall back.
/// An unacknowledged `/create` or `/run` still owns the attempt: the one-minute
/// backstop or work already admitted can start the installer.
#[cfg(windows)]
#[must_use]
pub fn register_and_run(task: &OneShotTask) -> Option<()> {
    match register_and_run_status(task) {
        TaskLaunch::NotStarted => None,
        TaskLaunch::Started | TaskLaunch::Pending => Some(()),
    }
}

#[cfg(windows)]
#[must_use]
pub fn register_and_run_status(task: &OneShotTask) -> TaskLaunch {
    register_and_run_with_lease(task, |_| true)
}

/// The updater persists its admission lease before each native submission and
/// clears it after an acknowledged phase. A failed lease write prevents the
/// submission; a failed clear conservatively leaves the lease in place.
#[cfg(windows)]
#[must_use]
pub fn register_and_run_with_lease(
    task: &OneShotTask,
    update_lease: impl FnMut(bool) -> bool,
) -> TaskLaunch {
    use std::os::windows::process::CommandExt;

    let Some(schtasks) = fsw_core::SystemBinary::Schtasks.path() else {
        return TaskLaunch::NotStarted;
    };
    let update_lease = std::cell::RefCell::new(update_lease);
    launch_registered_task(
        || register_after_with_lease(task, 1, &mut *update_lease.borrow_mut()),
        || {
            submit_task_run(
                Command::new(schtasks)
                    .args(["/run", "/tn", &task.name])
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null()),
                &mut *update_lease.borrow_mut(),
            )
        },
    )
}

fn submit_task_run(command: &mut Command, update_lease: &mut impl FnMut(bool) -> bool) -> TaskRun {
    if !update_lease(true) {
        return TaskRun::Refused;
    }
    let Ok(mut child) = command.spawn() else {
        return TaskRun::Refused;
    };
    match child.wait() {
        Ok(status) if status.success() => {
            let _ = update_lease(false);
            TaskRun::Started
        }
        Ok(_) | Err(_) => TaskRun::Unknown,
    }
}

/// Writes the script and registers the task **without** running it: it fires at
/// the one-minute backstop trigger instead.
///
/// The self-updater needs this. Phase 1a of its install ladder registers the
/// relaunch watchdog before it calls the Store, and may then have to replace
/// that same script with a different one — which is only safe while no
/// `cmd.exe` has the file open. A minute is far longer than that decision takes.
#[cfg(windows)]
#[must_use]
pub fn register_after_with_lease(
    task: &OneShotTask,
    delay_minutes: u16,
    update_lease: &mut impl FnMut(bool) -> bool,
) -> TaskRegistration {
    prepare_registration(task, delay_minutes, update_lease)
        .unwrap_or(TaskRegistration::NotRegistered)
}

#[cfg(windows)]
fn prepare_registration(
    task: &OneShotTask,
    delay_minutes: u16,
    update_lease: &mut impl FnMut(bool) -> bool,
) -> Option<TaskRegistration> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    let script = script_path(&task.name)?;
    let xml = script.with_extension("xml");
    let schtasks = fsw_core::SystemBinary::Schtasks.path()?;
    if let Some(parent) = script.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&script, &task.script).ok()?;

    // SAFETY: GetLocalTime only writes the SYSTEMTIME it is handed.
    let now = unsafe {
        let mut time = std::mem::zeroed();
        GetLocalTime(&raw mut time);
        time
    };
    let mut boundary = task_start_boundary(now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute);
    for _ in 1..delay_minutes {
        let bytes = boundary.as_bytes();
        let year = std::str::from_utf8(bytes.get(0..4)?).ok()?.parse().ok()?;
        let month = std::str::from_utf8(bytes.get(5..7)?).ok()?.parse().ok()?;
        let day = std::str::from_utf8(bytes.get(8..10)?).ok()?.parse().ok()?;
        let hour = std::str::from_utf8(bytes.get(11..13)?).ok()?.parse().ok()?;
        let minute = std::str::from_utf8(bytes.get(14..16)?).ok()?.parse().ok()?;
        boundary = task_start_boundary(year, month, day, hour, minute);
    }
    let definition = task_xml(&script.display().to_string(), &boundary);
    let mut utf16 = Vec::with_capacity(2 + definition.len() * 2);
    utf16.extend_from_slice(&[0xFF, 0xFE]);
    for unit in definition.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    if std::fs::write(&xml, utf16).is_err() {
        let _ = std::fs::remove_file(&script);
        return None;
    }
    let args = task_xml_args(&task.name, &xml.display().to_string());

    let registration = submit_registration(
        Command::new(schtasks)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        update_lease,
    );
    if registration == TaskRegistration::NotRegistered {
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(&xml);
    }
    Some(registration)
}

fn submit_registration(
    command: &mut Command,
    update_lease: &mut impl FnMut(bool) -> bool,
) -> TaskRegistration {
    if !update_lease(true) {
        return TaskRegistration::NotRegistered;
    }
    let Ok(mut child) = command.spawn() else {
        let _ = update_lease(false);
        return TaskRegistration::NotRegistered;
    };
    match child.wait() {
        Ok(status) if status.success() => {
            let _ = update_lease(false);
            TaskRegistration::Registered
        }
        // A request can admit the task before its command reports an error or
        // disappears. Neither a nonzero exit nor an unobserved wait is proof
        // that the task's delayed trigger cannot run.
        Ok(_) | Err(_) => TaskRegistration::Unknown,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskPresence {
    Present,
    Absent,
    Unknown,
}

fn task_query_script(name: &str) -> Option<String> {
    if !is_safe_task_literal(name) {
        return None;
    }
    // Only a missing *task* is definitive absence. A failure connecting to
    // the service or obtaining its root folder cannot establish ownership.
    // GetTask returns an HRESULT; ERROR_FILE_NOT_FOUND is 0x80070002.
    Some(format!(
        "$ErrorActionPreference = 'Stop'; \
         try {{ $service = New-Object -ComObject Schedule.Service; \
         $service.Connect(); $folder = $service.GetFolder('\\'); }} catch {{ exit 4 }}; \
         try {{ $null = $folder.GetTask('{name}'); exit 0 }} catch {{ \
         $failure = $_.Exception; \
         while ($failure.InnerException) {{ $failure = $failure.InnerException }}; \
         if ($failure.HResult -eq -2147024894) {{ exit 3 }}; exit 4 }}"
    ))
}

fn probe_task_presence(command: &mut Command, timeout: std::time::Duration) -> TaskPresence {
    let Ok(mut child) = command.spawn() else {
        return TaskPresence::Unknown;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => TaskPresence::Present,
                    Some(3) => TaskPresence::Absent,
                    _ => TaskPresence::Unknown,
                };
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return TaskPresence::Unknown;
            }
        }
    }
}

/// Whether a task may still own work. A confirmed missing task is false;
/// access, service, process or timeout failures conservatively answer true.
/// This lets acknowledged orphan tokens recover immediately without allowing
/// a failed query to license another installer.
#[cfg(windows)]
#[must_use]
pub fn task_exists(name: &str) -> bool {
    use std::os::windows::process::CommandExt;

    let Some(script) = task_query_script(name) else {
        return true;
    };
    let Some(powershell) = fsw_core::SystemBinary::PowerShell.path() else {
        return true;
    };
    probe_task_presence(
        Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        std::time::Duration::from_secs(10),
    ) != TaskPresence::Absent
}

/// Removes a task and the `.cmd` [`register_and_run`] wrote for it — the exact
/// inverse, for a task whose script never ran and so never deleted itself.
///
/// True only when `schtasks` reported the task gone; a task that was never there
/// is a failure by that measure, which is why callers treat this as best-effort.
#[cfg(windows)]
pub fn delete_task(name: &str) -> bool {
    use std::os::windows::process::CommandExt;

    if !is_safe_task_literal(name) {
        return false;
    }
    let Some(schtasks) = fsw_core::SystemBinary::Schtasks.path() else {
        return false;
    };
    // Stop a script which Task Scheduler has already started before removing
    // its definition and releasing the updater's ownership lock.
    let _ = Command::new(&schtasks)
        .args(["/end", "/tn", name])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if let Some(script) = script_path(name) {
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(script.with_extension("xml"));
    }
    Command::new(schtasks)
        .args(["/delete", "/tn", name, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    #[test]
    fn registration_failure_never_runs_a_task() {
        assert_eq!(
            super::launch_registered_task(
                || super::TaskRegistration::NotRegistered,
                || unreachable!()
            ),
            super::TaskLaunch::NotStarted,
        );
    }

    #[test]
    fn acknowledged_task_launch_does_not_cancel_it() {
        assert_eq!(
            super::launch_registered_task(
                || super::TaskRegistration::Registered,
                || super::TaskRun::Started
            ),
            super::TaskLaunch::Started,
        );
    }

    #[test]
    fn refused_immediate_run_keeps_the_registered_backstop_and_never_licenses_fallback() {
        assert_eq!(
            super::launch_registered_task(
                || super::TaskRegistration::Registered,
                || super::TaskRun::Refused
            ),
            super::TaskLaunch::Pending,
        );
    }

    #[test]
    fn unacknowledged_task_run_keeps_its_backstop_and_ownership() {
        assert_eq!(
            super::launch_registered_task(
                || super::TaskRegistration::Registered,
                || super::TaskRun::Unknown
            ),
            super::TaskLaunch::Pending,
        );
    }

    #[test]
    fn unacknowledged_registration_never_runs_or_licenses_fallback() {
        assert_eq!(
            super::launch_registered_task(|| super::TaskRegistration::Unknown, || unreachable!()),
            super::TaskLaunch::Pending,
        );
    }

    #[cfg(windows)]
    #[test]
    fn registration_spawn_failure_proves_no_submission() {
        let missing = std::env::temp_dir().join(format!(
            "fsw-registration-missing-{}.exe",
            std::process::id()
        ));
        assert!(!missing.exists());
        let mut phases = Vec::new();
        assert_eq!(
            super::submit_registration(&mut std::process::Command::new(&missing), &mut |pending| {
                phases.push(pending);
                true
            }),
            super::TaskRegistration::NotRegistered,
        );
        assert_eq!(phases, [true, false]);
        phases.clear();
        let run =
            super::submit_task_run(&mut std::process::Command::new(&missing), &mut |pending| {
                phases.push(pending);
                true
            });
        assert_eq!(run, super::TaskRun::Refused);
        assert_eq!(phases, [true]);
        assert_eq!(
            super::launch_registered_task(|| super::TaskRegistration::Registered, || run),
            super::TaskLaunch::Pending,
        );
    }

    #[cfg(windows)]
    #[test]
    fn helper_can_admit_work_before_registration_command_reports_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::process::CommandExt;

        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(self.0.join("register.ps1"));
                let _ = std::fs::remove_file(self.0.join("admitted.txt"));
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "fsw-registration-helper-{}-{nonce}",
            std::process::id()
        )));
        std::fs::create_dir(&fixture.0)?;
        let script = fixture.0.join("register.ps1");
        let marker = fixture.0.join("admitted.txt");
        std::fs::write(
            &script,
            "param([string]$MarkerPath, [int]$ExitCode)\n[System.IO.File]::WriteAllText($MarkerPath, 'admitted')\nexit $ExitCode\n",
        )?;
        let powershell = fsw_core::SystemBinary::PowerShell
            .path()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        // No Task Scheduler or product state is touched. The fixture proves
        // the same native spawn/wait boundary can observe an error only after
        // the child has admitted work.
        let command = |exit_code: i32| {
            let mut command = std::process::Command::new(&powershell);
            command
                .args(["-NoProfile", "-NonInteractive", "-File"])
                .arg(&script)
                .arg("-MarkerPath")
                .arg(&marker)
                .arg("-ExitCode")
                .arg(exit_code.to_string())
                .creation_flags(super::CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            command
        };
        let lease = std::cell::Cell::new(false);
        let registration = super::submit_registration(&mut command(9), &mut |pending| {
            lease.set(pending);
            true
        });
        assert_eq!(std::fs::read_to_string(&marker)?, "admitted");
        assert_eq!(registration, super::TaskRegistration::Unknown);
        assert!(lease.get());
        assert_eq!(
            super::launch_registered_task(|| registration, || unreachable!()),
            super::TaskLaunch::Pending,
        );
        std::fs::remove_file(&marker)?;
        let run = super::submit_task_run(&mut command(9), &mut |pending| {
            lease.set(pending);
            true
        });
        assert_eq!(std::fs::read_to_string(&marker)?, "admitted");
        assert_eq!(run, super::TaskRun::Unknown);
        assert!(lease.get());
        assert_eq!(
            super::launch_registered_task(|| super::TaskRegistration::Registered, || run),
            super::TaskLaunch::Pending,
        );
        std::fs::remove_file(&marker)?;
        assert_eq!(
            super::submit_registration(&mut command(9), &mut |_| false),
            super::TaskRegistration::NotRegistered,
        );
        assert!(!marker.exists());
        assert_eq!(
            super::submit_task_run(&mut command(9), &mut |_| false),
            super::TaskRun::Refused,
        );
        assert!(!marker.exists());
        let mut phases = Vec::new();
        assert_eq!(
            super::submit_registration(&mut command(0), &mut |pending| {
                phases.push(pending);
                true
            }),
            super::TaskRegistration::Registered,
        );
        assert_eq!(phases, [true, false]);
        phases.clear();
        assert_eq!(
            super::submit_task_run(&mut command(0), &mut |pending| {
                phases.push(pending);
                true
            }),
            super::TaskRun::Started,
        );
        assert_eq!(phases, [true, false]);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn generated_task_probe_distinguishes_absence_from_query_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::process::CommandExt;

        let powershell = fsw_core::SystemBinary::PowerShell
            .path()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let probe = super::task_query_script("fwdslash-update-test")
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let common = "\
            $global:TaskFolder = [pscustomobject]@{}; \
            $global:TaskService = [pscustomobject]@{}; \
            $global:TaskService | Add-Member ScriptMethod Connect {}; \
            $global:TaskService | Add-Member ScriptMethod GetFolder { $global:TaskFolder }; \
            function New-Object { param([string]$ComObject); $global:TaskService }; ";
        for (mock, expected) in [
            (
                "$global:TaskFolder | Add-Member ScriptMethod GetTask { param($Name); [pscustomobject]@{} }; ",
                super::TaskPresence::Present,
            ),
            (
                "$global:TaskFolder | Add-Member ScriptMethod GetTask { param($Name); throw [System.Runtime.InteropServices.COMException]::new('missing', -2147024894) }; ",
                super::TaskPresence::Absent,
            ),
            (
                "$global:TaskFolder | Add-Member ScriptMethod GetTask { param($Name); throw [System.Runtime.InteropServices.COMException]::new('access denied', -2147024891) }; ",
                super::TaskPresence::Unknown,
            ),
            (
                "$global:TaskService | Add-Member -Force ScriptMethod Connect { throw [System.Runtime.InteropServices.COMException]::new('service unavailable', -2147024894) }; ",
                super::TaskPresence::Unknown,
            ),
        ] {
            let script = format!("{common}{mock}{probe}");
            assert_eq!(
                super::probe_task_presence(
                    std::process::Command::new(&powershell)
                        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                        .creation_flags(super::CREATE_NO_WINDOW)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null()),
                    std::time::Duration::from_secs(10),
                ),
                expected,
                "{mock}",
            );
        }
        let missing = std::env::temp_dir().join("fsw-task-probe-missing.exe");
        assert!(!missing.exists());
        assert_eq!(
            super::probe_task_presence(
                &mut std::process::Command::new(missing),
                std::time::Duration::from_secs(1)
            ),
            super::TaskPresence::Unknown,
        );
        assert_eq!(
            super::probe_task_presence(
                std::process::Command::new(&powershell)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "Start-Sleep -Seconds 5"
                    ])
                    .creation_flags(super::CREATE_NO_WINDOW)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null()),
                std::time::Duration::from_millis(50),
            ),
            super::TaskPresence::Unknown,
        );
        assert!(super::task_query_script("unsafe'task").is_none());
        Ok(())
    }
    use super::{
        is_safe_task_literal, task_args, task_start_boundary, task_start_time, task_xml,
        task_xml_args, task_xml_with_arguments,
    };

    #[test]
    fn safe_literals_are_names_versions_and_families_only() {
        assert!(is_safe_task_literal("fwdslash-update"));
        assert!(is_safe_task_literal("fwdslash-orphan-cleanup"));
        assert!(is_safe_task_literal("0.0.4.0"));
        // A package family name and an AppId, the two literals the update
        // watchdog splices into its script.
        assert!(is_safe_task_literal("32827MikeFara.fwdslash_t6j5qexy2jpp2"));
        assert!(is_safe_task_literal("App"));
    }

    #[test]
    fn every_shell_metacharacter_is_rejected() {
        // Empty is not "trivially safe": an empty /tn is a syntax error and an
        // empty splice silently changes what a script means.
        assert!(!is_safe_task_literal(""));
        // cmd.exe: expansion, redirection, chaining, escaping, grouping.
        for value in [
            "a b", "a%b", "a&b", "a|b", "a<b", "a>b", "a^b", "a(b", "a)b", "a;b", "a,b", "a=b",
            "a+b", "a@b", "a#b", "a*b", "a?b", "a[b", "a]b", "a{b", "a}b", "a~b", "a$b", "a'b",
            "a\"b", "a`b", "a\\b", "a/b", "a\tb", "a\nb", "a\rb",
        ] {
            assert!(!is_safe_task_literal(value), "accepted {value:?}");
        }
        // Non-ASCII never reaches a command line either: schtasks and cmd.exe
        // disagree about the console code page.
        assert!(!is_safe_task_literal("café"));
        assert!(!is_safe_task_literal("日本語"));
    }

    #[test]
    fn start_time_formats_and_wraps_at_midnight() {
        assert_eq!(task_start_time(9, 5), "09:06");
        assert_eq!(task_start_time(0, 0), "00:01");
        assert_eq!(task_start_time(13, 0), "13:01");
        assert_eq!(task_start_time(9, 59), "10:00");
        // Midnight wrap must stay a valid HH:MM rather than "24:00".
        assert_eq!(task_start_time(23, 59), "00:00");
    }

    #[test]
    fn start_boundary_carries_the_next_calendar_day() {
        assert_eq!(
            task_start_boundary(2026, 9, 5, 23, 59),
            "2026-09-06T00:00:00"
        );
        assert_eq!(
            task_start_boundary(2026, 1, 31, 23, 59),
            "2026-02-01T00:00:00"
        );
        assert_eq!(
            task_start_boundary(2026, 12, 31, 23, 59),
            "2027-01-01T00:00:00"
        );
        assert_eq!(
            task_start_boundary(2024, 2, 28, 23, 59),
            "2024-02-29T00:00:00"
        );
        assert_eq!(
            task_start_boundary(2025, 2, 28, 23, 59),
            "2025-03-01T00:00:00"
        );
    }

    #[test]
    fn task_xml_is_locale_independent_and_escapes_paths() {
        let xml = task_xml(r"C:\Users\a & b\Temp\x.cmd", "2027-01-01T00:00:00");
        assert!(xml.contains("<StartBoundary>2027-01-01T00:00:00</StartBoundary>"));
        // No `<Arguments>` unless one was asked for, so the existing shape is
        // byte-identical and stage A of #137 changes nothing at runtime.
        assert!(!xml.contains("<Arguments>"));
        assert!(xml.contains("C:\\Users\\a &amp; b\\Temp\\x.cmd"));
        assert!(!xml.contains("/st"));
        assert_eq!(
            task_xml_args("fwdslash-update", r"C:\Temp\fwdslash-update.xml"),
            vec![
                "/create",
                "/tn",
                "fwdslash-update",
                "/xml",
                r"C:\Temp\fwdslash-update.xml",
                "/f"
            ]
        );
    }

    #[test]
    fn task_args_pass_the_script_as_a_bare_path() {
        let args = task_args(
            "fwdslash-update",
            r"C:\Users\a b\AppData\Local\Temp\fwdslash-update.cmd",
            "09:06",
        );
        assert_eq!(
            args,
            vec![
                "/create",
                "/tn",
                "fwdslash-update",
                "/sc",
                "once",
                "/st",
                "09:06",
                "/f",
                "/tr",
                r"C:\Users\a b\AppData\Local\Temp\fwdslash-update.cmd",
            ]
        );
        // /f, so a second registration overwrites rather than accumulating.
        assert!(args.iter().any(|argument| argument == "/f"));
        // /tr carries no embedded command line: nothing to re-quote, nothing to
        // chain onto.
        assert!(!args.iter().any(|argument| argument.contains(" & ")));
        assert!(!args.iter().any(|argument| argument.contains('"')));
    }

    #[test]
    fn a_space_in_the_profile_name_survives_argument_passing() {
        // The script path is handed to schtasks as one argv element, so a
        // space in it never needs quoting by us -- the test that would have
        // caught quoting the path by hand.
        let args = task_args("t", r"C:\Users\a b\Temp\t.cmd", "00:01");
        assert!(args.contains(&r"C:\Users\a b\Temp\t.cmd".to_string()));
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an interactive Task Scheduler; run explicitly after setting the test process compatibility layer"]
    #[allow(clippy::items_after_statements)]
    fn xml_registration_runs_an_isolated_harmless_task() {
        use std::time::{Duration, Instant};

        let name = format!("fsw-task-test-{}", std::process::id());
        struct Fixture {
            name: String,
            marker: std::path::PathBuf,
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                // Covers both a marker timeout and `/create` failing after it
                // wrote the per-attempt .cmd/.xml pair.
                let _ = super::delete_task(&self.name);
                let _ = std::fs::remove_file(&self.marker);
            }
        }
        let fixture = Fixture {
            marker: std::env::temp_dir().join(format!("{name}.marker")),
            name,
        };
        let _ = std::fs::remove_file(&fixture.marker);
        let script = format!(
            "@echo off\r\necho scheduler-ok>\"{}\"\r\nschtasks /delete /tn \"{name}\" /f >nul 2>&1\r\ndel /q \"%~dpn0.xml\" >nul 2>&1\r\ndel /q \"%~f0\"\r\n",
            fixture.marker.display(),
            name = fixture.name,
        );
        let task = super::OneShotTask::new(&fixture.name, script);
        assert!(super::register_and_run(&task).is_some());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !fixture.marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            fixture.marker.is_file(),
            "Task Scheduler did not execute the XML task"
        );
    }

    #[test]
    fn a_task_can_exec_a_binary_with_argv() {
        // Stage A of issue #137: the XML half of pointing a task at the signed
        // helper instead of a generated batch file. No caller uses it yet.
        let xml = task_xml_with_arguments(
            r"C:\Users\me\AppData\Local\ForwardSlashWindows\update\fwdslash-helper.exe",
            Some("update watchdog --previous 0.1.0.0 --relaunch broker"),
            "2027-01-01T00:00:00",
        );
        assert!(xml.contains(
            "<Command>C:\\Users\\me\\AppData\\Local\\ForwardSlashWindows\\update\\fwdslash-helper.exe</Command>"
        ));
        assert!(xml.contains(
            "<Arguments>update watchdog --previous 0.1.0.0 --relaunch broker</Arguments>"
        ));
        // `task_xml` is the no-arguments case and stays byte-identical.
        assert_eq!(
            task_xml("C:\\x.cmd", "2027-01-01T00:00:00"),
            task_xml_with_arguments("C:\\x.cmd", None, "2027-01-01T00:00:00")
        );
    }

    #[test]
    fn argv_is_xml_escaped_and_needs_nothing_else() {
        // Arguments reach CreateProcess, not a command interpreter, so XML
        // escaping is the whole requirement — the batch file's "no percent, no
        // quote" rule has no equivalent here. Prove the characters that would
        // break the *document* are handled.
        let xml = task_xml_with_arguments(
            "C:\\a.exe",
            Some("--x <&> \"q\" 100%"),
            "2027-01-01T00:00:00",
        );
        assert!(
            xml.contains("<Arguments>--x &lt;&amp;&gt; &quot;q&quot; 100%</Arguments>"),
            "{xml}"
        );
        // The document stays well formed: no bare angle bracket survives
        // inside the element.
        let inner = xml
            .split("<Arguments>")
            .nth(1)
            .and_then(|rest| rest.split("</Arguments>").next())
            .unwrap_or_default();
        assert!(!inner.contains('<'), "{inner}");
        assert!(!inner.contains('>'), "{inner}");
    }
}
