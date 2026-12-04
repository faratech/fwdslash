//! Native adapter installers for the shell integrations.
//!
//! Replaces the retired `tools/Install-*.ps1` / `Uninstall-*.ps1` scripts:
//! `fwdslash integration <id> enable|disable` runs entirely in this process
//! (~50 ms) instead of spawning PowerShell. Registry state lives in the real
//! hive via `reg.exe` (see `reg.rs`); file operations are direct because
//! packaged file writes to `%LOCALAPPDATA%` and `Documents` are not
//! virtualized (verified 2026-09-04).
//!
//! This module also owns the adapter payload version: `PAYLOAD_VERSION` is the
//! `Version` each adapter records in its marker key. Since #127 it names **no**
//! directory and appears in **no** profile block — both shell payloads live in
//! version-free directories (`…\ForwardSlashWindows\cmd` and
//! `…\ForwardSlashWindows\PowerShell\payload`) that are swapped by
//! rename-aside, so an upgrade never has to rewrite a file under `Documents`.

#[cfg(windows)]
pub mod cmd;
#[cfg(windows)]
pub mod powershell;
pub mod profile;
#[cfg(windows)]
pub mod reg;
pub mod state;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod transaction;

pub use state::Edition;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

/// `CREATE_NO_WINDOW` for the real-process children.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The adapter payload version of record. Derived from the crate version and
/// stored in each adapter's marker key, so a product bump marks every deployed
/// adapter as outdated — which is what drives the upgrade in
/// [`set_integration`]. It is the **only** place staleness is read from
/// (#127): never the profile block's fence text, which no longer carries it.
pub const PAYLOAD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A user-facing adapter failure. The message is shown verbatim.
///
/// `blocked` marks the one failure the caller has to distinguish rather than
/// merely print (#127): a `Documents` write Controlled Folder Access refused.
/// It carries all the way out to the CLI's exit code
/// ([`EXIT_BLOCKED`]), which the broker turns into its own balloon and the
/// settings window into an `InfoBar`.
#[derive(Debug, Clone)]
pub struct AdapterError {
    message: String,
    blocked: bool,
    confirmation: bool,
}

impl AdapterError {
    pub fn new(message: &str) -> Self {
        Self {
            message: message.to_string(),
            blocked: false,
            confirmation: false,
        }
    }

    /// A failure whose cause is a refused write to a guarded folder.
    pub fn blocked(message: &str) -> Self {
        Self {
            message: message.to_string(),
            blocked: true,
            confirmation: false,
        }
    }

    #[must_use]
    pub fn is_blocked(&self) -> bool {
        self.blocked
    }

    pub fn needs_confirmation(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            blocked: false,
            confirmation: true,
        }
    }
}

/// `fwdslash integration <id> enable|disable` exit codes beyond the original
/// 0/1/2 (#127). Both are refusals a person has to act on, and both are
/// deliberately distinct from the generic failure so the broker and the
/// settings window can say something specific.
///
/// A profile change the background sweep is not allowed to make.
pub const EXIT_NEEDS_CONFIRMATION: i32 = 4;
/// A profile write Controlled Folder Access (or a like restriction) refused.
pub const EXIT_BLOCKED: i32 = 5;

impl core::fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AdapterError {}

impl From<std::io::Error> for AdapterError {
    fn from(error: std::io::Error) -> Self {
        // Permission-denied is never just "a file operation failed": on the
        // profile path it is almost always Controlled Folder Access, and it
        // used to reach the user as nothing at all (#127).
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            return Self::blocked(&format!(
                "The file write {BLOCKED_WRITE_GUIDANCE} ({error})"
            ));
        }
        Self::new(&format!("file operation failed ({error})."))
    }
}

/// Maps a `windows-registry` error (its `Error` type is private, so this
/// takes any Display — a mapping helper rather than a `From` impl).
pub fn registry_error(error: impl core::fmt::Display) -> AdapterError {
    AdapterError::new(&format!("registry read failed ({error})."))
}

/// Handles `fwdslash integration <id> <enable|disable>` for the shell
/// adapters (the `windows` integration is registry-only and stays in
/// `main.rs`).
///
/// `user_initiated` is `false` for the broker's startup sweep and the settings
/// window's launch sweep, and `true` only when a person asked. A background run
/// may swap the `%LOCALAPPDATA%` payload — that is the whole upgrade now — but
/// must never write the user's `profile.ps1` (#127).
///
/// Exit codes: 0 success/no-op, 1 failure, 2 unknown id,
/// [`EXIT_NEEDS_CONFIRMATION`] a profile change only the user may authorise,
/// [`EXIT_BLOCKED`] a profile write Controlled Folder Access refused.
pub fn set_integration(id: &str, enabled: bool, user_initiated: bool) -> i32 {
    #[cfg(windows)]
    {
        let _transaction = match transaction::AdapterTransaction::acquire() {
            Ok(guard) => guard,
            Err(error) => return report_adapter_error(&error),
        };
        if let Err(error) =
            powershell::recover_all(user_initiated).and_then(|()| cmd::recover_upgrade())
        {
            return report_adapter_error(&error);
        }
        let edition = match id {
            "cmd" => None,
            "windows-powershell" => Some(state::Edition::WindowsPowerShell),
            "powershell" => Some(state::Edition::PowerShell),
            _ => return 2,
        };

        // PowerShell 7 must exist before its adapter can be installed.
        if enabled
            && edition == Some(state::Edition::PowerShell)
            && !fsw_core::executable_available("pwsh.exe")
        {
            println!("PowerShell 7 is not installed.");
            return 1;
        }

        let marker_key = match edition {
            None => fsw_core::CMD_ADAPTER_KEY.to_string(),
            Some(edition) => format!(
                "{}{}",
                fsw_core::POWERSHELL_ADAPTER_ROOT,
                edition.registry_leaf()
            ),
        };
        let label = match edition {
            None => "cmd",
            Some(edition) => edition.display_name(),
        };
        if edition.is_none()
            && let Err(error) = cmd::recover_upgrade()
        {
            return report_adapter_error(&error);
        }

        // Idempotence applies to enabled, installed adapters only. Disable
        // must reach uninstall for prepared/removing markers so an interrupted
        // transaction can recover. Uninstall handles an absent marker itself.
        // An exception to the enable no-op is an
        // `installed` marker naming an older payload than this build ships.
        // Both adapters stage and retain the working deployment through upgrade.
        let mut upgrading = false;
        if enabled && fsw_core::adapter_installed(&marker_key) {
            let installed_version = fsw_core::adapter_version(&marker_key);
            if installed_version.as_deref() == Some(PAYLOAD_VERSION) {
                // Already current, so nothing else runs today — but a machine
                // upgraded before the prune existed still has stranded
                // `PowerShell\<version>` directories and this no-op is the
                // only path the broker ever reaches for it.
                if let Some(edition) = edition {
                    return current_version_noop(edition, user_initiated);
                }
                prune_leftover_dirs();
                return 0;
            }
            println!(
                "Upgrading the {label} adapter from {} to {PAYLOAD_VERSION}.",
                installed_version.as_deref().unwrap_or("an earlier version")
            );
            upgrading = true;
        }

        // Before staging anything: if no marker references the payload tree at
        // all, it is debris a deferred delete failed to remove — drop it rather
        // than install on top of it (#37).
        if enabled {
            prune_orphaned_payload_tree();
        }

        let controller = std::env::current_exe().unwrap_or_default();

        // A PowerShell upgrade no longer goes through uninstall+install: when
        // the deployed block is already the stable one, swapping the payload
        // directory is the whole job and `Documents` is never touched (#127).
        if upgrading && let Some(edition) = edition {
            let result = powershell::upgrade(edition, &controller, user_initiated);
            return match result {
                Ok(powershell::UpgradeOutcome::Upgraded) => {
                    powershell::prune_orphaned_module_dirs();
                    prune_leftover_dirs();
                    0
                }
                Ok(powershell::UpgradeOutcome::NeedsConfirmation) => {
                    eprintln!("{MIGRATION_PENDING_MESSAGE}");
                    EXIT_NEEDS_CONFIRMATION
                }
                Err(error) => report_adapter_error(&error),
            };
        }

        // Cmd upgrades preserve the working hook and original snapshot while
        // replacing its payload; PowerShell already returned above.
        let result = match (edition, enabled) {
            (None, true) if upgrading => cmd::upgrade(&controller),
            (None, true) => cmd::install(&controller),
            (None, false) => cmd::uninstall(),
            (Some(edition), true) => powershell::install(edition, &controller),
            (Some(edition), false) => powershell::uninstall(edition),
        };

        match result {
            Ok(()) => {
                // Every successful PowerShell enable sweeps the stranded
                // version directories too; uninstall already prunes its own.
                if enabled && edition.is_some() {
                    powershell::prune_orphaned_module_dirs();
                }
                prune_leftover_dirs();
                0
            }
            Err(error) => report_adapter_error(&error),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (id, enabled, user_initiated);
        1
    }
}

/// What the CLI says when a background sweep found a profile change it is not
/// allowed to make. Written to stderr so it reaches the settings window's
/// `InfoBar`, and paired with [`EXIT_NEEDS_CONFIRMATION`] so the broker can
/// balloon it (#127).
pub const MIGRATION_PENDING_MESSAGE: &str = "The PowerShell integration needs a change to your PowerShell profile that only you can \
     approve. Open Settings and turn the PowerShell integration off and on again (or run \
     \"fwdslash integration powershell enable\") to apply it.";

/// The `enable` no-op for a PowerShell adapter whose marker already records
/// this build's payload version.
///
/// It is not always a no-op: a legacy versioned block may still be sitting in
/// the profile (an install migrated its marker but not its `Documents` file, or
/// a hand edit). Rewriting it is a `Documents` write, so only an explicit user
/// action pays for it (#127).
#[cfg(windows)]
fn current_version_noop(edition: state::Edition, user_initiated: bool) -> i32 {
    let controller = std::env::current_exe().unwrap_or_default();
    match powershell::upgrade(edition, &controller, user_initiated) {
        Ok(powershell::UpgradeOutcome::Upgraded) => {}
        Ok(powershell::UpgradeOutcome::NeedsConfirmation) => {
            eprintln!("{MIGRATION_PENDING_MESSAGE}");
            return EXIT_NEEDS_CONFIRMATION;
        }
        Err(error) => return report_adapter_error(&error),
    }
    powershell::prune_orphaned_module_dirs();
    prune_leftover_dirs();
    0
}

/// Prints an adapter failure and maps it onto the exit code: a
/// Controlled Folder Access refusal gets its own, so the broker and the
/// settings window can name it (#127).
#[cfg(windows)]
fn report_adapter_error(error: &AdapterError) -> i32 {
    eprintln!("{error}");
    if error.confirmation {
        EXIT_NEEDS_CONFIRMATION
    } else if error.is_blocked() {
        EXIT_BLOCKED
    } else {
        1
    }
}

/// Best-effort removal of every shell adapter during `fwdslash uninstall`.
/// Individual failures are reported but do not stop the others.
pub fn sweep_uninstall() -> i32 {
    #[cfg(windows)]
    let _transaction = match transaction::AdapterTransaction::acquire() {
        Ok(guard) => guard,
        Err(error) => return report_adapter_error(&error),
    };
    #[cfg(windows)]
    if let Err(error) = powershell::recover_all(true).and_then(|()| cmd::recover_upgrade()) {
        return report_adapter_error(&error);
    }
    let mut worst = 0;
    #[cfg(windows)]
    for (id, label) in [
        ("cmd", "Command Prompt"),
        ("windows-powershell", "Windows PowerShell"),
        ("powershell", "PowerShell 7"),
    ] {
        // Prepared/removing records need the same recovery as installed ones.
        // Both uninstallers treat an absent marker as a successful no-op.
        let code = set_integration(id, false, true);
        if code != 0 {
            println!("The {label} adapter could not be removed automatically.");
            worst = 1;
        }
    }
    // With both editions gone, nothing references the shared module tree any
    // more: drop the leftover version directories and the empty state folder.
    // Unconditional, so an install that never had a marker to remove still
    // clears directories a previous release stranded.
    #[cfg(windows)]
    {
        powershell::prune_orphaned_module_dirs();
        // Rename-aside leftovers from an interrupted swap are nobody's any more
        // once the adapters are gone (#127).
        prune_leftover_dirs();
    }
    worst
}

/// `DETACHED_PROCESS` — the self-clean's delayed directory delete must outlive
/// this process and not share its console.
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// One adapter's health for `fwdslash doctor` / `integrations`: a display
/// label and a one-line status (#37).
pub fn health_report() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        let mut lines = vec![("Command Prompt".to_string(), cmd_health_status())];
        let policies = execution_policy_statuses();
        for (label, edition) in [
            ("Windows PowerShell", state::Edition::WindowsPowerShell),
            ("PowerShell 7", state::Edition::PowerShell),
        ] {
            lines.push((label.to_string(), ps_health_status(edition)));
            // The policy is a property of the edition, not of the install, so
            // it is reported whether or not the adapter is on: it is the
            // difference between "installed and doing nothing" and "installed
            // and working" (#45).
            if let Some(status) = policies.iter().find(|status| status.edition == edition) {
                lines.push((
                    format!("{label} execution policy"),
                    status.status_line().to_string(),
                ));
            }
        }
        lines
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// One edition's effective execution policy, for the health lines and for
/// `fwdslash integrations --json` (#45).
#[cfg(windows)]
pub struct PolicyStatus {
    pub edition: state::Edition,
    /// What `Get-ExecutionPolicy` printed in that edition's own shell.
    pub reported: String,
    pub blocked: bool,
    /// The fix, empty unless `blocked`.
    pub remedy: String,
    /// The rendered `doctor` / `integrations` line.
    status: String,
}

#[cfg(windows)]
impl PolicyStatus {
    pub fn status_line(&self) -> &str {
        &self.status
    }
}

/// Probes each PowerShell edition's effective execution policy. One child
/// shell per edition, skipped entirely when the edition is not installed on
/// the machine (no `pwsh.exe`), and never fatal: an edition that cannot be
/// asked is simply absent from the result.
#[cfg(windows)]
pub fn execution_policy_statuses() -> Vec<PolicyStatus> {
    let editions = [
        state::Edition::WindowsPowerShell,
        state::Edition::PowerShell,
    ];
    std::thread::scope(|scope| {
        let handles: Vec<_> = editions
            .into_iter()
            .map(|edition| {
                scope.spawn(move || {
                    let (reported, verdict) = powershell::execution_policy_verdict(edition)?;
                    let status = state::policy_health_status(&reported, &verdict);
                    Some(PolicyStatus {
                        edition,
                        reported: reported.trim().to_string(),
                        blocked: verdict.is_blocked(),
                        remedy: verdict
                            .blocked()
                            .map_or_default(|block| block.remedy.clone()),
                        status,
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .collect()
    })
}

#[cfg(windows)]
fn ps_health_status(edition: state::Edition) -> String {
    match powershell::profile_health(edition) {
        profile::ProfileHealth::Clean => {
            if fsw_core::adapter_installed(&format!(
                "{}{}",
                fsw_core::POWERSHELL_ADAPTER_ROOT,
                edition.registry_leaf()
            )) {
                // Installed but no block: the write that should have put one
                // there is the thing to explain, and a Controlled Folder Access
                // block is the usual cause (#37).
                if powershell::profile_write_blocked(edition) {
                    "installed, but the profile is not writable — Controlled Folder Access may be blocking it".to_string()
                } else {
                    "installed, no profile block".to_string()
                }
            } else {
                "not installed".to_string()
            }
        }
        profile::ProfileHealth::Healthy => "healthy".to_string(),
        profile::ProfileHealth::Orphaned(version) => {
            format!(
                "orphaned profile block for {}",
                profile::version_label(&version)
            )
        }
        profile::ProfileHealth::MigrationPending(version) => format!(
            "legacy profile block for {} — run \"fwdslash integration {} enable\" to migrate it",
            profile::version_label(&version),
            edition.cli_id()
        ),
        profile::ProfileHealth::UpdatePending => format!(
            "installed, but the profile block needs an update — run \"fwdslash integration {} enable\" to apply it",
            edition.cli_id()
        ),
        profile::ProfileHealth::Duplicated => "duplicate profile blocks".to_string(),
    }
}

#[cfg(windows)]
fn cmd_health_status() -> String {
    match cmd::health() {
        cmd::CmdHealth::Clean => "not installed".to_string(),
        cmd::CmdHealth::Healthy => "healthy".to_string(),
        cmd::CmdHealth::Orphaned => "orphaned AutoRun hook (missing fsw-autorun.cmd)".to_string(),
    }
}

/// Repairs a single adapter's shell-integration hygiene (#37) and prints a
/// `label: status — outcome` line. Exit 0 always: a repair that cannot run is
/// reported, not fatal.
pub fn repair_integration(id: &str) -> i32 {
    #[cfg(windows)]
    {
        let _transaction = match transaction::AdapterTransaction::acquire() {
            Ok(guard) => guard,
            Err(error) => return report_adapter_error(&error),
        };
        if let Err(error) = powershell::recover_all(true).and_then(|()| cmd::recover_upgrade()) {
            return report_adapter_error(&error);
        }
        // `fwdslash integration <id> repair` is typed by a person, so the
        // profile write it may need is authorised (#127).
        let controller = std::env::current_exe().unwrap_or_default();
        match id {
            "cmd" => {
                let before = cmd::repair();
                report_cmd_repair(before);
                prune_leftover_dirs();
            }
            "windows-powershell" => report_ps_repair(
                "Windows PowerShell",
                state::Edition::WindowsPowerShell,
                &controller,
            ),
            "powershell" => {
                report_ps_repair("PowerShell 7", state::Edition::PowerShell, &controller);
            }
            _ => return 2,
        }
        0
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        1
    }
}

#[cfg(windows)]
fn report_cmd_repair(result: Result<cmd::CmdHealth, AdapterError>) {
    match result {
        // Health after the repair attempt: Orphaned here means the restore was
        // refused (a third party changed AutoRun) or there is no marker to
        // restore from — reported, not silently claimed as fixed.
        Ok(cmd::CmdHealth::Orphaned) => {
            println!(
                "Command Prompt: orphaned AutoRun hook — could not repair automatically (reconcile AutoRun and retry)"
            );
        }
        Ok(_) => println!("Command Prompt: healthy"),
        Err(error) => println!("Command Prompt: repair failed ({error})"),
    }
}

#[cfg(windows)]
fn report_ps_repair(label: &str, edition: state::Edition, controller: &Path) {
    match powershell::repair(edition, controller, true) {
        Ok(profile::ProfileHealth::Healthy | profile::ProfileHealth::Clean) => {
            println!("{label}: healthy");
        }
        Ok(profile::ProfileHealth::Orphaned(version)) => {
            println!(
                "{label}: orphaned profile block for {} — repaired",
                profile::version_label(&version)
            );
        }
        Ok(profile::ProfileHealth::MigrationPending(version)) => {
            println!(
                "{label}: legacy profile block for {} — migrated",
                profile::version_label(&version)
            );
        }
        Ok(profile::ProfileHealth::UpdatePending) => {
            println!("{label}: profile block needed an update — applied");
        }
        Ok(profile::ProfileHealth::Duplicated) => {
            println!("{label}: duplicate profile blocks — repaired");
        }
        Err(error) => println!("{label}: repair failed ({error})"),
    }
}

/// Repairs every shell adapter's hygiene (#37). The broker's startup sweep and
/// the settings window's launch sweep both invoke this (via
/// `fwdslash repair-adapters`) so an orphaned or duplicated block self-heals on
/// the next run. Best effort; exit 0.
pub fn repair_all() -> i32 {
    #[cfg(windows)]
    {
        let _transaction = match transaction::AdapterTransaction::acquire() {
            Ok(guard) => guard,
            Err(error) => return report_adapter_error(&error),
        };
        if let Err(error) = powershell::recover_all(false).and_then(|()| cmd::recover_upgrade()) {
            return report_adapter_error(&error);
        }
        let controller = std::env::current_exe().unwrap_or_default();
        let _ = cmd::repair();
        // `user_initiated = false`: this is the background sweep, and it may
        // not write a `Documents` file. A repair that needs one is reported by
        // `integrations`, not performed here (#127).
        let mut needs_confirmation = false;
        for edition in [
            state::Edition::WindowsPowerShell,
            state::Edition::PowerShell,
        ] {
            if matches!(
                powershell::repair(edition, &controller, false),
                Ok(profile::ProfileHealth::MigrationPending(_)
                    | profile::ProfileHealth::UpdatePending
                    | profile::ProfileHealth::Orphaned(_)
                    | profile::ProfileHealth::Duplicated)
            ) {
                needs_confirmation = true;
            }
        }
        powershell::prune_orphaned_module_dirs();
        // A payload tree no marker names is debris from a deferred delete that
        // never completed (#37), and a rename-aside leftover is debris from an
        // interrupted swap (#127).
        prune_orphaned_payload_tree();
        prune_leftover_dirs();
        if needs_confirmation {
            eprintln!("{MIGRATION_PENDING_MESSAGE}");
            return EXIT_NEEDS_CONFIRMATION;
        }
        0
    }
    #[cfg(not(windows))]
    {
        1
    }
}

/// The orphan self-clean (`fwdslash uninstall --orphaned`), invoked by a
/// leftover shell hook on the next shell start after the product was removed
/// without running code (an MSIX uninstall). Confirms the product is really
/// gone, then runs the transactional sweep and deletes every trace — including
/// the directory it is running from (#37 addendum).
pub fn cleanup_orphaned() -> i32 {
    #[cfg(windows)]
    {
        let _transaction = match transaction::AdapterTransaction::acquire() {
            Ok(guard) => guard,
            Err(error) => return report_adapter_error(&error),
        };
        if let Err(error) = powershell::recover_all(true).and_then(|()| cmd::recover_upgrade()) {
            return report_adapter_error(&error);
        }
        // Slow confirm: the cheap probe already failed for the hook to call us,
        // so re-check every signal. A transient alias blip during an in-flight
        // update must never destroy a live install.
        let mut probes = Vec::new();
        if let Some(probe) = cmd::recorded_probe() {
            probes.push(probe);
        }
        for edition in [
            state::Edition::WindowsPowerShell,
            state::Edition::PowerShell,
        ] {
            if let Some(probe) = powershell::recorded_probe(edition) {
                probes.push(probe);
            }
        }
        if product_present(&probes) {
            return 0;
        }

        // Product confirmed gone. Restore the profiles / AutoRun byte-exact
        // through the transactional sweep (cmd still refuses if a third party
        // changed AutoRun), then belt-and-braces strip anything a refused or
        // missing-recovery uninstall could have left behind.
        if sweep_uninstall() != 0 {
            return 1;
        }
        strip_all_ps_profiles();
        // The cmd analogue: a refused uninstall leaves our `call` in AutoRun,
        // and deleting the payload under it would break every console start.
        let _ = cmd::strip_autorun_hook();

        // Wipe the settings hive + adapter markers, and the unpackaged-only Run
        // value (a packaged orphan has neither).
        let _ = reg::delete_tree("Software\\ForwardSlashWindows");
        let _ = reg::delete_value(fsw_core::RUN_KEY, fsw_core::RUN_VALUE);
        // The protocol registration goes only if it is still ours — the normal
        // uninstall refuses to remove another application's handler, and so
        // does this.
        if protocol_is_ours() {
            let _ = reg::delete_tree(fsw_core::PROTOCOL_KEY);
        }

        // Delete the payload tree, scheduling the running directory's own
        // removal for after this process exits — but never while AutoRun still
        // calls into it.
        if cmd::autorun_still_hooked() {
            return 0;
        }
        schedule_payload_delete();
        0
    }
    #[cfg(not(windows))]
    {
        1
    }
}

/// Whether `HKCU\Software\Classes\fwdslash` still names *our* handler.
///
/// `set_settings_protocol` writes `"<dir>\fswsettings.exe" "%1"` and refuses to
/// remove the key when another application has since taken the scheme; the
/// orphan self-clean keeps that promise rather than deleting a handler that is
/// no longer ours.
#[cfg(windows)]
fn protocol_is_ours() -> bool {
    use windows_registry::CURRENT_USER;

    let command_key = format!(r"{}\shell\open\command", fsw_core::PROTOCOL_KEY);
    let Ok(key) = CURRENT_USER.open(&command_key) else {
        // No handler registered at all: nothing of ours to remove.
        return false;
    };
    let Ok(command) = key.get_string("") else {
        return false;
    };
    let command = command.to_ascii_lowercase();
    command.contains("fswsettings.exe") || command.contains("fwdslash.exe")
}

/// Belt-and-braces removal of any fwdslash block left in either edition's
/// default profile, used by the orphan self-clean when a marker-driven restore
/// could not run.
#[cfg(windows)]
fn strip_all_ps_profiles() {
    let Ok(documents) = documents_dir() else {
        return;
    };
    for folder in ["WindowsPowerShell", "PowerShell"] {
        let path = documents.join(folder).join("profile.ps1");
        let Ok(snapshot) = transaction::ProfileSnapshot::read(&path) else {
            continue;
        };
        let Some(bytes) = snapshot.bytes.as_deref() else {
            continue;
        };
        let cleaned = profile::strip_fwdslash_blocks(bytes);
        if cleaned == bytes {
            continue;
        }
        if cleaned.is_empty() {
            let _ = snapshot.replace(&path, None);
        } else {
            let _ = snapshot.replace(&path, Some(&cleaned));
        }
    }
}

/// The fixed name of the one-shot cleanup task. Fixed rather than per-run so
/// repeated self-cleans overwrite one task (`/f`) instead of accumulating them:
/// at most one can ever be left behind.
pub const CLEANUP_TASK_NAME: &str = "fwdslash-orphan-cleanup";

// The one-shot task machinery is shared with the self-updater and now lives in
// `crate::scheduled_task`. The cleanup path reaches it through
// `register_and_run`, so these two names survive only for the tests that were
// written against them here — hence `cfg(test)`, which is also what keeps them
// from reading as an unused re-export in a normal build.
#[cfg(test)]
pub use crate::scheduled_task::task_args as cleanup_task_args;
#[cfg(test)]
pub use crate::scheduled_task::task_start_time;

/// The batch file the cleanup task runs: wait for this process to exit, remove
/// only adapter-owned payload directories, then delete the task and itself.
/// Every path is quoted, so a space in the profile-independent
/// `%LOCALAPPDATA%` path is safe.
#[must_use]
pub fn cleanup_script_body(
    payload_dir: &Path,
    task_name: &str,
    ping: &Path,
    schtasks: &Path,
) -> Option<String> {
    let payload_dir = cleanup_batch_path(payload_dir)?;
    let ping = cleanup_batch_path(ping)?;
    let schtasks = cleanup_batch_path(schtasks)?;
    if !crate::scheduled_task::is_safe_task_literal(task_name) {
        return None;
    }
    Some(format!(
        "@echo off\r\n\
         \"{ping}\" -n 3 127.0.0.1 >nul\r\n\
         rd /s /q \"{payload_dir}\\cmd\"\r\n\
         rd /s /q \"{payload_dir}\\PowerShell\"\r\n\
         rd \"{payload_dir}\" 2>nul\r\n\
         \"{schtasks}\" /delete /tn \"{task_name}\" /f >nul 2>&1\r\n\
         del /q \"%~dpn0.xml\" >nul 2>&1\r\n\
         del /q \"%~f0\"\r\n"
    ))
}

fn cleanup_batch_path(path: &Path) -> Option<&str> {
    let path = path.to_str()?;
    (!path.is_empty()
        && !path.bytes().any(|byte| {
            matches!(
                byte,
                b'\"' | b'%' | b'&' | b'|' | b'^' | b'<' | b'>' | b'\r' | b'\n'
            )
        }))
    .then_some(path)
}

/// Whether `payload` is exactly the tree the self-clean is allowed to remove.
/// The deferred delete runs `rd /s /q`, so this is the last line of defence
/// against ever pointing it anywhere else.
#[must_use]
pub fn is_payload_tree(payload: &Path, local_app_data: &Path) -> bool {
    payload == local_app_data.join("ForwardSlashWindows")
}

/// Removes `%LOCALAPPDATA%\ForwardSlashWindows`, deferring the running
/// directory's own deletion to a **one-shot per-user scheduled task**.
///
/// A detached `cmd.exe` child is not enough: when the triggering shell was
/// itself launched inside a job object (WSL interop is the case that exposed
/// this), the whole process tree — including a `DETACHED_PROCESS` child — is
/// killed the moment the launching command returns, so the delete never ran.
/// Measured on the dev host: the detached helper spawns but never deletes, and
/// `CREATE_BREAKAWAY_FROM_JOB` does not even spawn (the job forbids breakaway,
/// `CreateProcess` fails). The Task Scheduler service starts the script in its
/// own session, outside any job we are in, so it always survives.
///
/// The task is created (backstop trigger one minute out) *and* run immediately;
/// the script waits ~2 s for this process to exit, deletes the tree, then
/// removes the task and itself. Idempotent: an already-gone tree is not an
/// error and `/f` overwrites any previous task of the same name.
#[cfg(windows)]
fn schedule_payload_delete() {
    let Ok(local_app_data) = local_app_data() else {
        return;
    };
    let payload = local_app_data.join("ForwardSlashWindows");
    if !is_payload_tree(&payload, &local_app_data) {
        return;
    }
    // Delayed deletion must never name a directory a fresh enable will reuse.
    // Retire the currently orphaned trees while the transaction mutex is held.
    let retired = payload.join(format!(".orphan-cleanup-{}", new_transaction_id()));
    if std::fs::create_dir(&retired).is_err() {
        return;
    }
    for name in ["cmd", "PowerShell"] {
        let live = payload.join(name);
        if live.exists() {
            // Loaded images that cannot move remain for a later locked sweep.
            // No delayed helper is permitted to delete their stable names.
            let _ = std::fs::rename(&live, retired.join(name));
        }
    }
    let Some(ping) = fsw_core::SystemBinary::Ping.path() else {
        return;
    };
    let Some(schtasks) = fsw_core::SystemBinary::Schtasks.path() else {
        return;
    };
    let Some(script) = cleanup_script_body(&retired, CLEANUP_TASK_NAME, &ping, &schtasks) else {
        return;
    };
    let task = crate::scheduled_task::OneShotTask::new(CLEANUP_TASK_NAME, script);
    if crate::scheduled_task::register_and_run(&task).is_some() {
        return;
    }
    // No usable Task Scheduler: fall back to a detached child. Try to break
    // away from any job first; if that is refused, spawn plainly — which still
    // works for an ordinary interactive shell.
    spawn_detached_delete(&retired);
}

/// The pre-scheduled-task fallback: a detached `cmd.exe` that waits, then
/// deletes. Kept because it is enough for an ordinary interactive shell.
#[cfg(windows)]
fn spawn_detached_delete(payload: &Path) {
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    let Some(cmd) = fsw_core::SystemBinary::Cmd.path() else {
        return;
    };
    let Some(ping) = fsw_core::SystemBinary::Ping.path() else {
        return;
    };
    let system32 = cmd
        .parent()
        .unwrap_or_else(|| Path::new(r"C:\Windows\System32"));
    for flags in [
        CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
        CREATE_NO_WINDOW | DETACHED_PROCESS,
    ] {
        let spawned = Command::new(&cmd)
            .args(["/d", "/s", "/c"])
            .raw_arg(
                r#"""%FSW_PING%" -n 3 127.0.0.1 >nul & rd /s /q "%FSW_PAYLOAD%\cmd" & rd /s /q "%FSW_PAYLOAD%\PowerShell" & rd "%FSW_PAYLOAD%" 2>nul""#,
            )
            .env("FSW_PING", &ping)
            .env("FSW_PAYLOAD", payload)
            .current_dir(system32)
            .creation_flags(flags)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return;
        }
    }
}

/// Whether any adapter marker key exists at all — including a half-finished
/// `prepared`/`removing` transaction, which must not be swept out from under.
#[cfg(windows)]
fn any_adapter_marker_present() -> bool {
    use windows_registry::CURRENT_USER;
    [
        fsw_core::CMD_ADAPTER_KEY.to_owned(),
        format!("{}WindowsPowerShell", fsw_core::POWERSHELL_ADAPTER_ROOT),
        format!("{}PowerShell", fsw_core::POWERSHELL_ADAPTER_ROOT),
    ]
    .iter()
    .any(|path| match CURRENT_USER.open(path) {
        Ok(_) => true,
        Err(error) => error.code().0.cast_unsigned() != 0x8007_0002,
    })
}

/// Belt and braces for a deferred delete that never completed: when no adapter
/// marker references it at all, the whole `%LOCALAPPDATA%\ForwardSlashWindows`
/// tree is stale and goes before anything new is staged into it. Best effort
/// and silent; never touches a tree any marker still names.
#[cfg(windows)]
pub fn prune_orphaned_payload_tree() {
    let Ok(_transaction) = transaction::AdapterTransaction::acquire() else {
        return;
    };
    if powershell::recover_all(false)
        .and_then(|()| cmd::recover_upgrade())
        .is_err()
    {
        return;
    }
    if any_adapter_marker_present() || powershell::has_recovery_state() {
        return;
    }
    let Ok(local_app_data) = local_app_data() else {
        return;
    };
    let payload = local_app_data.join("ForwardSlashWindows");
    if is_payload_tree(&payload, &local_app_data) && payload.is_dir() {
        prune_adapter_directories(&payload);
    }
    // The task that was going to do this is stale for the same reason, and it
    // is not harmless: its `rd /s /q` names the tree we are about to stage a
    // fresh payload into, and its backstop trigger can still be an hour away.
    // The script deletes its own task, but only once it has run.
    let _ = crate::scheduled_task::delete_task(CLEANUP_TASK_NAME);
}

/// Removes only adapter-owned payload directories. Update staging and unknown
/// sibling data are separate owners and must survive an adapter repair sweep.
#[cfg(windows)]
fn prune_adapter_directories(payload: &Path) {
    let Ok(children) = std::fs::read_dir(payload) else {
        return;
    };
    for child in children.flatten() {
        let name = child.file_name();
        let name = name.to_string_lossy();
        if name.eq_ignore_ascii_case("cmd")
            || name.eq_ignore_ascii_case("PowerShell")
            || name.starts_with(".cmd-staging-")
            || name.starts_with(".powershell-staging-")
        {
            let _ = std::fs::remove_dir_all(child.path());
        }
    }
}

/// Whether a directory name inside `%LOCALAPPDATA%\ForwardSlashWindows` (or,
/// with `in_powershell_dir`, inside its `PowerShell` subdirectory) is a
/// rename-aside leftover of an interrupted or completed swap (#127).
///
/// Two stranded `cmd.removing-*` directories were found on a live host: the
/// mechanism creates them deliberately and deletes them best-effort, so
/// something has to come back for the ones a crash or a locked file left.
/// Deliberately narrow — only names the adapters themselves generate.
#[must_use]
pub fn is_prunable_leftover(name: &str, in_powershell_dir: bool) -> bool {
    const ROOT_PREFIXES: [&str; 5] = [
        "cmd.removing-",
        "cmd.rollback-",
        ".cmd-staging-",
        ".cmd-rollback-",
        ".orphan-cleanup-",
    ];
    const POWERSHELL_INFIXES: [&str; 3] = [".removing-", ".staging-", ".rollback-"];

    if in_powershell_dir {
        // `payload.removing-<id>`, `payload.staging-<id>` and the pre-#127
        // `<version>.staging-<id>` all match; `payload`, `state` and a version
        // directory do not.
        return POWERSHELL_INFIXES.iter().any(|infix| {
            name.split_once(infix)
                .is_some_and(|(head, tail)| !head.is_empty() && !tail.is_empty())
        });
    }
    ROOT_PREFIXES
        .iter()
        .any(|prefix| name.len() > prefix.len() && name.starts_with(prefix))
        || name.starts_with(".powershell-staging-")
}

/// Deletes every rename-aside leftover both adapters can strand (#127), in the
/// payload root and in the PowerShell payload directory.
///
/// Skips the one directory a cmd uninstall may still be using: while the marker
/// says `removing`, its recorded `RemovalPath` is live recovery state, not
/// debris. Best effort and silent throughout; no path is ever logged.
#[cfg(windows)]
pub fn prune_leftover_dirs() {
    let Ok(_transaction) = transaction::AdapterTransaction::acquire() else {
        return;
    };
    if powershell::recover_all(false)
        .and_then(|()| cmd::recover_upgrade())
        .is_err()
    {
        return;
    }
    let Ok(local_app_data) = local_app_data() else {
        return;
    };
    let root = local_app_data.join("ForwardSlashWindows");
    if !root.is_dir() {
        return;
    }
    let in_flight = cmd::active_removal_path();
    let Ok(mut protected) = powershell::active_payload_paths() else {
        return;
    };
    protected.extend(cmd::active_upgrade_paths());
    let sweep = |directory: &Path, in_powershell_dir: bool| {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
            {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !is_prunable_leftover(name, in_powershell_dir) {
                continue;
            }
            let path = entry.path();
            if in_flight
                .as_deref()
                .is_some_and(|active| Path::new(active) == path)
            {
                continue;
            }
            if protected.iter().any(|active| active == &path) {
                continue;
            }
            let _ = std::fs::remove_dir_all(&path);
        }
    };
    sweep(&root, false);
    sweep(&root.join("PowerShell"), true);
}

/// The payload directory for an adapter kind, relative to the executable:
/// a packaged install carries `shell\` beside the exes; a dev build run from
/// `target\<triple>\release` falls back to the repo checkout.
#[cfg(windows)]
pub fn payload_source_dir(kind: &str) -> Result<PathBuf, AdapterError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .ok_or_else(|| AdapterError::new("could not locate the executable directory"))?;
    let packaged = exe_dir.join("shell").join(kind);
    if packaged.is_dir() {
        return Ok(packaged);
    }
    for ancestor in exe_dir.ancestors().skip(1) {
        let repo = ancestor.join("shell").join(kind);
        if repo.is_dir() {
            return Ok(repo);
        }
    }
    Err(AdapterError::new(&format!(
        "the {kind} shell payload could not be located next to the executable or in the repository"
    )))
}

#[cfg(windows)]
pub fn local_app_data() -> Result<PathBuf, AdapterError> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| AdapterError::new("%LOCALAPPDATA% is not set."))
}

/// The per-user app-execution alias both packaged flavors register:
/// `%LOCALAPPDATA%\Microsoft\WindowsApps\fwdslash.exe`. It is user-readable
/// (unlike the `WindowsApps` install root) and vanishes when the package is
/// removed, which makes it the cheap "is the product still installed" probe
/// the shell hooks test on every start (#37 addendum).
#[cfg(windows)]
pub fn app_execution_alias() -> Option<PathBuf> {
    local_app_data().ok().map(|dir| {
        dir.join("Microsoft")
            .join("WindowsApps")
            .join("fwdslash.exe")
    })
}

/// The product-presence probe recorded in an adapter's marker at install time.
/// Its absence arms the shell hook's self-clean.
///
/// Packaged: the package's own app-data folder,
/// `%LOCALAPPDATA%\Packages\<package family>`, resolved from the *actual*
/// family at install time so either flavor works. It exists while the package
/// is registered, survives updates (closing the in-flight-update race), and is
/// removed by an MSIX uninstall. Deliberately **not** the app-execution alias:
/// a user can turn that off under Settings > Apps > App execution aliases,
/// which would silently disable the integration and spawn a self-clean on
/// every shell start.
///
/// Unpackaged: the directory the real controller runs from.
#[cfg(windows)]
pub fn product_probe_path(controller: &Path) -> PathBuf {
    if fsw_core::has_package_identity() {
        if let (Some(family), Ok(local_app_data)) = (fsw_core::package_family(), local_app_data()) {
            return local_app_data.join("Packages").join(family);
        }
        if let Some(alias) = app_execution_alias() {
            return alias;
        }
    }
    // Unpackaged (or, defensively, a packaged build we could not resolve a
    // family for): the real controller's own directory proves it is present.
    controller
        .parent()
        .map_or_else(|| controller.to_path_buf(), Path::to_path_buf)
}

/// The slow product-presence confirm, run only after the cheap probe has
/// already failed (`--orphaned`): the alias, any recorded install directory,
/// or — last — whether either package flavor is still registered. Conservative
/// on error: an appx query that cannot even run counts as "present" so a
/// transient failure never destroys a live install.
#[cfg(windows)]
pub fn product_present(recorded_probes: &[String]) -> bool {
    // Cheap: the recorded probes (the package app-data folder, or the
    // unpackaged install directory) and the app-execution alias — plain file
    // system checks. Slow, and only paid when every cheap check has failed:
    // an appx registration query.
    let cheap_probe_present = recorded_probes
        .iter()
        .any(|probe| !probe.is_empty() && Path::new(probe).exists())
        || app_execution_alias().is_some_and(|path| path.is_file());
    let slow_confirm_present =
        !cheap_probe_present && appx_registered(fsw_core::STORE_IDENTITY_NAME);
    !state::product_confirmed_gone(cheap_probe_present, slow_confirm_present)
}

/// Whether a package with `identity_name` (shared by both flavors) is still
/// registered for this user. Spawns in-box Windows PowerShell — acceptable
/// because this only runs on the rare cleanup path. Returns `true` (present) if
/// the query cannot be run at all.
#[cfg(windows)]
fn appx_registered(identity_name: &str) -> bool {
    let Some(shell) = fsw_core::SystemBinary::PowerShell.path() else {
        return true;
    };
    let script = format!(
        "if (Get-AppxPackage -Name '{}') {{ exit 0 }} else {{ exit 1 }}",
        identity_name.replace('\'', "''")
    );
    Command::new(&shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |status| status.success())
}

/// The real Documents folder, following `OneDrive` redirection
/// (`SHGetKnownFolderPath`, not `%USERPROFILE%\Documents`).
#[cfg(windows)]
pub fn documents_dir() -> Result<PathBuf, AdapterError> {
    use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath};

    unsafe {
        let mut path = std::ptr::null_mut();
        let status =
            SHGetKnownFolderPath(&FOLDERID_Documents, 0, std::ptr::null_mut(), &raw mut path);
        if status != 0 || path.is_null() {
            return Err(AdapterError::new("could not locate the Documents folder"));
        }
        let mut len = 0usize;
        while *path.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(path, len));
        windows_sys::Win32::System::Com::CoTaskMemFree(path.cast());
        Ok(PathBuf::from(text))
    }
}

/// Collision-resistant transaction id for staging/rollback names: tick plus
/// process id. Not a GUID — it only has to be unique within one user session.
#[cfg(windows)]
pub fn new_transaction_id() -> String {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{:x}-{:x}-{:x}",
        unsafe { GetTickCount64() },
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Creates a directory through `cmd.exe` — a real process, so the directory
/// lands in the real file system even when this process is packaged (MSIX
/// virtualization would otherwise redirect it into `LocalCache`, where
/// unpackaged shells can never see the adapter payload). Already-existing
/// directories are fine.
#[cfg(windows)]
pub fn real_make_dir(path: &Path) -> Result<(), AdapterError> {
    let cmd = fsw_core::SystemBinary::Cmd
        .path()
        .ok_or_else(|| AdapterError::new("cmd.exe was not found."))?;
    let output = Command::new(cmd)
        .args(["/d", "/s", "/c"])
        .raw_arg(r#""mkdir "%FSW_DIR%"""#)
        .env("FSW_DIR", path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| AdapterError::new(&format!("mkdir could not be started ({error}).")))?;
    if output.status.success() || path.is_dir() {
        return Ok(());
    }
    Err(AdapterError::new(&format!(
        "could not create the adapter directory: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Copies one file through `cmd.exe` (real process — see `real_make_dir`).
/// Sources may live in the package's `WindowsApps` directory (readable by path);
/// destinations land in the real file system.
///
/// The size is compared afterwards: `copy` is binary for a file-to-file copy,
/// but the deployed `ForwardSlashWindows.psm1` carries an Authenticode
/// `# SIG #` block in the signed builds, and a copy that ended early — an
/// ASCII-mode truncation at a `Ctrl+Z` byte, a full disk — would deploy a
/// module whose bytes no longer match its signature. Refusing beats deploying
/// a partial payload (#45).
#[cfg(windows)]
pub fn real_copy_file(source: &Path, destination_dir: &Path) -> Result<(), AdapterError> {
    let file_name = source
        .file_name()
        .ok_or_else(|| AdapterError::new("invalid payload source name"))?;
    let cmd = fsw_core::SystemBinary::Cmd
        .path()
        .ok_or_else(|| AdapterError::new("cmd.exe was not found."))?;
    let destination = destination_dir.join(file_name);
    let output = Command::new(cmd)
        .args(["/d", "/s", "/c"])
        .raw_arg(r#""copy /y /b "%FSW_SRC%" "%FSW_DST%"""#)
        .env("FSW_SRC", source)
        .env("FSW_DST", &destination)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| AdapterError::new(&format!("copy could not be started ({error}).")))?;
    if output.status.success() && destination.is_file() {
        let copied = std::fs::metadata(&destination).map(|data| data.len());
        let original = std::fs::metadata(source).map(|data| data.len());
        if let (Ok(copied), Ok(original)) = (copied, original)
            && copied != original
        {
            return Err(AdapterError::new(&format!(
                "{} was deployed incompletely ({copied} of {original} bytes)",
                file_name.to_string_lossy()
            )));
        }
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if detail.is_empty() {
        return Err(AdapterError::new(&format!(
            "could not deploy {}",
            file_name.to_string_lossy()
        )));
    }
    Err(AdapterError::new(&format!(
        "could not deploy {}: {}",
        file_name.to_string_lossy(),
        detail
    )))
}

/// Whether a failed write to a path whose parent directory exists should be
/// reported as a Controlled Folder Access block.
///
/// Access-denied is the obvious signature. The subtle one (#37): CFA does
/// **not** always surface as `ERROR_ACCESS_DENIED` — on the dev host a blocked
/// `CreateFile` for the temp file `write_atomic` creates inside a protected
/// `Documents` subfolder came back as `ERROR_FILE_NOT_FOUND`, which used to be
/// reported as the useless "The system cannot find the file specified". A
/// "not found" only means a block when the containing folder is actually
/// there; otherwise it is a genuinely missing path.
#[must_use]
pub fn looks_like_blocked_write(error_text: &str, parent_exists: bool) -> bool {
    let denied = error_text.contains("os error 5") || error_text.contains("Access is denied");
    let not_found = error_text.contains("os error 2")
        || error_text.contains("cannot find the file")
        || error_text.contains("cannot find the path");
    denied || (not_found && parent_exists)
}

/// The user-facing explanation for a blocked profile write.
pub const BLOCKED_WRITE_GUIDANCE: &str = "was blocked by Windows Controlled Folder Access, or the folder is otherwise not writable. Allow Forward Slash Windows under Windows Security > Virus & threat protection > Ransomware protection > Allow an app through Controlled folder access, then try again.";

/// Wraps a file error with Controlled Folder Access guidance when the failure
/// looks like a Defender block against `target`.
#[cfg(windows)]
pub fn explain_file_error(error: &AdapterError, what: &str, target: &Path) -> AdapterError {
    let text = error.to_string();
    let parent_exists = target.parent().is_some_and(Path::is_dir);
    if looks_like_blocked_write(&text, parent_exists) {
        return AdapterError::blocked(&format!("{what} {BLOCKED_WRITE_GUIDANCE}"));
    }
    if error.confirmation {
        return AdapterError::needs_confirmation(&text);
    } else if error.is_blocked() {
        return AdapterError::blocked(&text);
    }
    AdapterError::new(&text)
}

/// Atomic file replacement: write to a sibling temp file, flush, then rename
/// over the destination (Windows rename replaces existing files).
#[cfg(windows)]
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), AdapterError> {
    use std::io::Write;

    let directory = path
        .parent()
        .ok_or_else(|| AdapterError::new("invalid profile path"))?;
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".fsw-{}.tmp", new_transaction_id()));
    let result = (|| -> Result<(), AdapterError> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if temporary.exists() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
