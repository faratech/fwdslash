//! Tests for the pure adapter decision and byte-format logic (state.rs,
//! profile.rs). The Win32 I/O in cmd.rs/powershell.rs is exercised by the
//! manual verification matrix; everything decided here is what that I/O
//! feeds on.

#![allow(clippy::panic)]

use super::profile;
use super::state;

#[test]
fn empty_originals_remain_present_but_orphan_hooks_do_not() {
    assert!(profile::original_profile_present(true, b"", b""));
    assert!(!profile::original_profile_present(false, b"", b""));
    assert!(!profile::original_profile_present(true, b"old block", b""));
    assert!(profile::original_profile_present(true, b"user", b"user"));
    assert!(!profile::should_delete_profile(0, true));
    assert!(state::original_autorun_present(true, "", ""));
    assert!(!state::original_autorun_present(false, "", ""));
    assert!(!state::original_autorun_present(true, "call old-hook", ""));
    assert!(state::original_autorun_present(
        true,
        "%SystemRoot%",
        "%SystemRoot%"
    ));
}

#[cfg(windows)]
#[test]
fn orphan_cleanup_preserves_updater_and_unrelated_data() {
    let root = std::env::temp_dir().join(format!("fsw-prune-{}", super::new_transaction_id()));
    for child in [
        "cmd",
        "PowerShell",
        ".cmd-staging-test",
        "update",
        "unrelated",
    ] {
        std::fs::create_dir_all(root.join(child))
            .unwrap_or_else(|error| panic!("create test child: {error}"));
        std::fs::write(root.join(child).join("sentinel"), b"keep")
            .unwrap_or_else(|error| panic!("write test sentinel: {error}"));
    }
    super::prune_adapter_directories(&root);
    for child in ["cmd", "PowerShell", ".cmd-staging-test"] {
        assert!(!root.join(child).exists());
    }
    for child in ["update", "unrelated"] {
        assert_eq!(
            std::fs::read(root.join(child).join("sentinel"))
                .unwrap_or_else(|error| panic!("read test sentinel: {error}")),
            b"keep"
        );
    }
    std::fs::remove_dir_all(root).unwrap_or_else(|error| panic!("remove test root: {error}"));
}

// ---------------------------------------------------------------------------
// state.rs — marker classification and decisions
// ---------------------------------------------------------------------------

#[test]
fn classify_knows_the_three_transaction_states() {
    assert_eq!(state::classify("prepared"), state::MarkerState::Prepared);
    assert_eq!(state::classify("installed"), state::MarkerState::Installed);
    assert_eq!(state::classify("removing"), state::MarkerState::Removing);
}

#[test]
fn classify_rejects_everything_else() {
    for text in ["", "Installed", "INSTALL", "garbage"] {
        assert_eq!(
            state::classify(text),
            state::MarkerState::Unknown,
            "{text:?}"
        );
    }
}

#[test]
fn cmd_install_refuses_installed_and_recovers_interrupted() {
    assert_eq!(
        state::decide_cmd_install(false, state::MarkerState::Unknown),
        state::InstallDecision::Proceed
    );
    assert_eq!(
        state::decide_cmd_install(true, state::MarkerState::Installed),
        state::InstallDecision::AlreadyInstalled
    );
    for marker_state in [state::MarkerState::Prepared, state::MarkerState::Removing] {
        assert_eq!(
            state::decide_cmd_install(true, marker_state),
            state::InstallDecision::RecoverRequired,
            "{marker_state:?}"
        );
    }
}

#[test]
fn ps_install_treats_installed_as_a_friendly_noop() {
    assert_eq!(
        state::decide_ps_install(true, state::MarkerState::Installed),
        state::InstallDecision::AlreadyInstalled
    );
    assert_eq!(
        state::decide_ps_install(false, state::MarkerState::Unknown),
        state::InstallDecision::Proceed
    );
    assert_eq!(
        state::decide_ps_install(true, state::MarkerState::Prepared),
        state::InstallDecision::RecoverRequired
    );
}

#[test]
fn cmd_uninstall_not_installed_is_a_success_noop() {
    assert_eq!(
        state::decide_cmd_uninstall(
            false,
            state::MarkerState::Unknown,
            state::AutorunVerdict::Changed
        ),
        state::UninstallDecision::NotInstalled
    );
}

#[test]
fn cmd_uninstall_refuses_unknown_state_and_foreign_autorun() {
    assert_eq!(
        state::decide_cmd_uninstall(
            true,
            state::MarkerState::Unknown,
            state::AutorunVerdict::Matches
        ),
        state::UninstallDecision::UnknownState
    );
    assert_eq!(
        state::decide_cmd_uninstall(
            true,
            state::MarkerState::Installed,
            state::AutorunVerdict::Changed
        ),
        state::UninstallDecision::AutoRunChanged
    );
}

#[test]
fn cmd_uninstall_proceeds_when_autorun_matches_either_snapshot() {
    assert_eq!(
        state::decide_cmd_uninstall(
            true,
            state::MarkerState::Installed,
            state::AutorunVerdict::Matches
        ),
        state::UninstallDecision::Proceed
    );
}

#[test]
fn ps_uninstall_refuses_unknown_state() {
    assert_eq!(
        state::decide_ps_uninstall(true, state::MarkerState::Unknown),
        state::UninstallDecision::UnknownState
    );
    for marker_state in [
        state::MarkerState::Prepared,
        state::MarkerState::Installed,
        state::MarkerState::Removing,
    ] {
        assert_eq!(
            state::decide_ps_uninstall(true, marker_state),
            state::UninstallDecision::Proceed,
            "{marker_state:?}"
        );
    }
}

#[test]
fn installed_autorun_appends_verbatim_with_ampersand() {
    let marker = "call \"C:\\fsw\\fsw-autorun.cmd\"";
    assert_eq!(
        state::installed_autorun("", marker),
        marker,
        "empty original keeps only the marker"
    );
    assert_eq!(
        state::installed_autorun("   ", marker),
        marker,
        "whitespace-only original counts as empty"
    );
    assert_eq!(
        state::installed_autorun("echo hi", marker),
        "echo hi & call \"C:\\fsw\\fsw-autorun.cmd\""
    );
    // Trailing space is preserved verbatim — the restore must be byte-exact.
    assert_eq!(
        state::installed_autorun("echo hi ", marker),
        "echo hi  & call \"C:\\fsw\\fsw-autorun.cmd\""
    );
}

#[test]
fn judge_autorun_accepts_installed_or_original() {
    let installed = "call \"x\"";
    let original = "echo hi";
    assert_eq!(
        state::judge_autorun(false, "", installed, original),
        state::AutorunVerdict::Matches,
        "absent value matches (nothing to restore)"
    );
    assert_eq!(
        state::judge_autorun(true, installed, installed, original),
        state::AutorunVerdict::Matches
    );
    assert_eq!(
        state::judge_autorun(true, original, installed, original),
        state::AutorunVerdict::Matches
    );
    assert_eq!(
        state::judge_autorun(true, "something else", installed, original),
        state::AutorunVerdict::Changed
    );
}

#[test]
fn judge_autorun_tolerates_the_0_0_2_one_character_truncation() {
    // 0.0.2 truncation compatibility rule: `installed` may be `current` plus
    // exactly one trailing character, because that is the damage 0.0.2's
    // byte-first NUL strip did to the value it read back.
    let installed = "call \"C:\\fsw\\fsw-autorun.cmd\"";
    let truncated = "call \"C:\\fsw\\fsw-autorun.cmd";
    let original = "echo hi";
    assert_eq!(
        state::judge_autorun(true, truncated, installed, original),
        state::AutorunVerdict::Matches,
        "one missing trailing character is the known 0.0.2 damage"
    );
    // And no further. Two characters short is a real third-party edit.
    assert_eq!(
        state::judge_autorun(true, "call \"C:\\fsw\\fsw-autorun.cm", installed, original),
        state::AutorunVerdict::Changed
    );
    // A one-character difference that is not a prefix is still Changed.
    assert_eq!(
        state::judge_autorun(
            true,
            "call \"C:\\fsw\\fsw-autorun.cmdX",
            installed,
            original
        ),
        state::AutorunVerdict::Changed
    );
    // An empty current value never counts as a truncation of anything.
    assert_eq!(
        state::judge_autorun(true, "", "x", original),
        state::AutorunVerdict::Changed
    );
    // The tolerance is one-sided: `original` is still compared exactly.
    assert_eq!(
        state::judge_autorun(true, "echo h", installed, original),
        state::AutorunVerdict::Changed
    );
}

#[test]
fn other_edition_swaps() {
    assert_eq!(
        state::other_edition(state::Edition::WindowsPowerShell),
        state::Edition::PowerShell
    );
    assert_eq!(
        state::other_edition(state::Edition::PowerShell),
        state::Edition::WindowsPowerShell
    );
}

#[test]
fn shared_module_removed_unless_the_other_edition_pins_the_same_version() {
    assert!(
        state::remove_shared_module(None, "0.0.3"),
        "the other edition has no marker: this directory is the last reference"
    );
    assert!(
        !state::remove_shared_module(Some("0.0.3"), "0.0.3"),
        "the other edition still loads this exact directory"
    );
    assert!(
        state::remove_shared_module(Some("0.0.2"), "0.0.3"),
        "the other edition names a different directory, so it cannot pin this one"
    );
    // The 0.0.2 bug in one line: keying on marker presence alone stranded
    // every version directory whenever both editions were installed.
    assert!(state::remove_shared_module(Some("0.0.1"), "0.0.2"));
}

// ---------------------------------------------------------------------------
// reg.rs — REG_SZ / REG_EXPAND_SZ decoding (the 0.0.2 truncation)
// ---------------------------------------------------------------------------

/// A `RegGetValueW` buffer: UTF-16LE plus `terminators` trailing NUL units.
#[cfg(windows)]
fn reg_bytes(text: &str, terminators: usize) -> Vec<u8> {
    let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    for _ in 0..terminators {
        bytes.extend_from_slice(&[0x00, 0x00]);
    }
    bytes
}

#[cfg(windows)]
#[test]
fn decode_reg_string_keeps_a_trailing_ascii_character() {
    // The exact shape that blocked the upgrade: 0.0.2 popped the zero high
    // byte of the closing quote and then dropped the orphaned low byte.
    let value = r#"call "C:\Users\me\AppData\Local\ForwardSlashWindows\cmd\fsw-autorun.cmd""#;
    assert_eq!(super::reg::decode_reg_string(&reg_bytes(value, 1)), value);
    assert!(super::reg::decode_reg_string(&reg_bytes(value, 1)).ends_with('"'));
}

#[cfg(windows)]
#[test]
fn decode_reg_string_handles_every_terminator_count() {
    for terminators in [0, 1, 2, 3] {
        assert_eq!(
            super::reg::decode_reg_string(&reg_bytes("echo hi", terminators)),
            "echo hi",
            "{terminators} terminator(s)"
        );
    }
}

#[cfg(windows)]
#[test]
fn decode_reg_string_decodes_an_empty_value() {
    assert_eq!(super::reg::decode_reg_string(&[]), "");
    assert_eq!(super::reg::decode_reg_string(&[0x00, 0x00]), "");
    assert_eq!(super::reg::decode_reg_string(&[0x00, 0x00, 0x00, 0x00]), "");
}

#[cfg(windows)]
#[test]
fn decode_reg_string_preserves_a_non_ascii_last_character() {
    // U+00E9 is E9 00 in UTF-16LE — the same zero high byte, same 0.0.2 loss.
    assert_eq!(
        super::reg::decode_reg_string(&reg_bytes("caf\u{e9}", 1)),
        "caf\u{e9}"
    );
    // A code unit with a non-zero high byte was never affected; still exact.
    assert_eq!(
        super::reg::decode_reg_string(&reg_bytes("\u{65e5}", 1)),
        "\u{65e5}"
    );
}

#[cfg(windows)]
#[test]
fn decode_reg_string_leaves_expand_sz_references_verbatim() {
    // RRF_NOEXPAND data: the %VAR% must survive into the AutoRun snapshot.
    let value = r"%SystemRoot%\System32\x.cmd";
    assert_eq!(super::reg::decode_reg_string(&reg_bytes(value, 1)), value);
}

#[cfg(windows)]
#[test]
fn decode_reg_string_ignores_a_trailing_odd_byte() {
    // A malformed size can leave half a code unit; drop it rather than pad it.
    let mut bytes = reg_bytes("hi", 0);
    bytes.push(0x41);
    assert_eq!(super::reg::decode_reg_string(&bytes), "hi");
}

// ---------------------------------------------------------------------------
// profile.rs — byte formats
// ---------------------------------------------------------------------------

#[test]
fn detect_encoding_reads_every_bom() {
    assert_eq!(
        profile::detect_encoding(&[0x00, 0x00, 0xFE, 0xFF]),
        profile::ProfileEncoding::Utf32Be
    );
    assert_eq!(
        profile::detect_encoding(&[0xFF, 0xFE, 0x00, 0x00]),
        profile::ProfileEncoding::Utf32Le
    );
    assert_eq!(
        profile::detect_encoding(&[0xFE, 0xFF]),
        profile::ProfileEncoding::Utf16Be
    );
    assert_eq!(
        profile::detect_encoding(&[0xFF, 0xFE]),
        profile::ProfileEncoding::Utf16Le
    );
    assert_eq!(
        profile::detect_encoding(b"plain"),
        profile::ProfileEncoding::Utf8
    );
    assert_eq!(
        profile::detect_encoding(&[]),
        profile::ProfileEncoding::Utf8
    );
    // Preserved quirk: a UTF-16LE payload whose next unit starts with 0x00
    // matches the UTF-32LE probe first.
    assert_eq!(
        profile::detect_encoding(&[0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00]),
        profile::ProfileEncoding::Utf32Le
    );
}

#[test]
fn encode_never_prepends_a_bom() {
    // UTF-16LE of "abc" must start with 'a' (0x61 0x00), not a BOM.
    assert_eq!(
        profile::encode("abc", profile::ProfileEncoding::Utf16Le),
        vec![0x61, 0x00, 0x62, 0x00, 0x63, 0x00]
    );
    assert_eq!(
        profile::encode("abc", profile::ProfileEncoding::Utf8),
        b"abc".to_vec()
    );
    assert_eq!(
        profile::encode("a", profile::ProfileEncoding::Utf16Be),
        vec![0x00, 0x61]
    );
    assert_eq!(
        profile::encode("a", profile::ProfileEncoding::Utf32Le),
        vec![0x61, 0x00, 0x00, 0x00]
    );
}

#[test]
fn encode_round_trips_through_utf16() {
    let text = "dir /etc ← 日本語";
    let bytes = profile::encode(text, profile::ProfileEncoding::Utf16Le);
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    assert_eq!(String::from_utf16(&units).ok().as_deref(), Some(text));
}

/// A guarded block for the tests: the fixed probe/controller keep the layout
/// assertions focused on the parts #37 changed.
fn ps_block(module: &str, original_non_empty: bool) -> String {
    profile::block_text(&profile::BlockParams {
        module_path: module,
        probe_path: "C:\\Local\\Packages\\Fam_abc",
        alias_path: "C:\\Local\\Microsoft\\WindowsApps\\fwdslash.exe",
        controller_path: "C:\\ctl\\fwdslash.exe",
        original_non_empty,
    })
}

#[test]
fn block_text_renders_the_guarded_form() {
    // The payload directory is version-free since #127, so the module path in
    // the block is a literal that never moves.
    let module = r"C:\Users\me\AppData\Local\ForwardSlashWindows\PowerShell\payload\ForwardSlashWindows.psm1";
    let block = ps_block(module, false);
    assert!(block.starts_with("# >>> Forward Slash Windows >>>\r\n"));
    assert!(block.contains(&format!("$m = '{module}'\r\n")));
    // The import is guarded by Test-Path, never a bare Import-Module (#37); the
    // product counts as present when EITHER the probe folder or the
    // app-execution alias is there, so switching the alias off in Settings
    // cannot look like an uninstall; and the self-clean is launched detached so
    // a shell never blocks on it.
    assert!(block.contains("$p = 'C:\\Local\\Packages\\Fam_abc'\r\n"));
    assert!(block.contains("$a = 'C:\\Local\\Microsoft\\WindowsApps\\fwdslash.exe'\r\n"));
    // `$a -and` guards the alias: an unresolvable %LOCALAPPDATA% renders it
    // empty, and a bare `Test-Path -LiteralPath ''` throws on every shell start.
    assert!(block.contains(
        "if (([System.IO.Directory]::Exists($p)) -or ($a -and [System.IO.File]::Exists($a))) { if ([System.IO.File]::Exists($m)) {\r\n"
    ));
    assert!(block.contains(
        "} } elseif ([System.IO.File]::Exists($c)) { Start-Process -FilePath $c -ArgumentList 'uninstall','--orphaned' -WindowStyle Hidden -ErrorAction SilentlyContinue }\r\n"
    ));
    assert!(
        !block.contains("Import-Module -Name 'C:"),
        "no unguarded literal-path import"
    );
    // #134: the block installs stubs and imports nothing at profile time. The
    // only Import-Module in it is inside the lazy helper, reached on the first
    // slash argument.
    assert!(
        !block.contains("Import-Module -Name $m "),
        "no eager import of the module at profile time"
    );
    assert!(block.contains("Import-Module -Name $global:FswStubModule -Global -Force\r\n"));
    for stub in [
        "function global:Invoke-FswStubChildItem {",
        "function global:Invoke-FswStubSetLocation {",
        "function global:Invoke-FswStubPushLocation {",
    ] {
        assert!(block.contains(stub), "missing stub: {stub}");
    }
    // The location stubs keep the proxy parameter metadata, so binding before
    // the flip is identical to binding after it.
    assert!(block.contains(
        "        [Parameter(Position = 0, ParameterSetName = 'Path', ValueFromPipeline = $true)]\r\n"
    ));
    assert!(block.contains("        [switch]$UseTransaction\r\n"));
    // Every alias the module owns is claimed by a stub first.
    for alias in ["dir", "ls", "cd", "chdir", "sl", "pushd"] {
        assert!(
            block.contains(&format!(
                "Set-Item -Path alias:{alias} -Value Invoke-FswStub"
            )),
            "alias not stubbed: {alias}"
        );
    }
    // Never a Utility cmdlet at profile time: `Set-Alias` alone would cost
    // ~70 ms of Microsoft.PowerShell.Utility load in a session that has not
    // already paid it. The alias: provider is Management, which the native
    // passthrough needs anyway.
    assert!(
        !block.contains("Set-Alias"),
        "no Utility cmdlet at profile time"
    );
    // No slash argument means no import and no registry read at all, and
    // pipeline input is preserved before the first slash argument loads the
    // module.
    assert!(block.contains("    if ($MyInvocation.ExpectingInput) {\r\n"));
    assert!(
        block.contains("        $input | Microsoft.PowerShell.Management\\Get-ChildItem @args\r\n")
    );
    assert!(block.contains("        Microsoft.PowerShell.Management\\Get-ChildItem @args\r\n"));
    assert!(block.ends_with("# <<< Forward Slash Windows <<<\r\n"));
    // The whole point of #127: no version and no transaction id anywhere, so
    // the bytes are identical release to release and the Documents write that
    // Controlled Folder Access blocked simply never happens.
    assert!(!block.contains(super::PAYLOAD_VERSION));
    // No blank-line prefix when the original was empty.
    assert!(!block.starts_with("\r\n"));
}

#[test]
fn block_text_escapes_quotes_and_prefixes_nonempty_originals() {
    let block = ps_block("C:\\it's", true);
    assert!(block.starts_with("\r\n"));
    assert!(block.contains("$m = 'C:\\it''s'\r\n"));
}

#[test]
fn strip_restores_the_true_original_utf8() {
    let original = b"Write-Host hi\r\n".to_vec();
    let block = ps_block("C:\\m.psm1", true);
    let mut installed = original.clone();
    installed.extend_from_slice(block.as_bytes());
    assert_eq!(profile::strip_fwdslash_blocks(&installed), original);
}

#[test]
fn strip_restores_empty_when_the_original_was_absent() {
    let block = ps_block("C:\\m.psm1", false);
    assert_eq!(
        profile::strip_fwdslash_blocks(block.as_bytes()),
        [] as [u8; 0]
    );
}

#[test]
fn strip_removes_every_block_on_a_multi_version_upgrade() {
    // The append-not-replace bug (#37): a profile carrying an old block and a
    // new one must strip back to the genuine original, and both are detected.
    let original = b"# my profile\r\n".to_vec();
    let old = legacy_block("0.0.1", "old", "C:\\old\\m.psm1", true);
    let new = ps_block("C:\\new\\m.psm1", true);
    let mut polluted = original.clone();
    polluted.extend_from_slice(old.as_bytes());
    polluted.extend_from_slice(new.as_bytes());
    assert_eq!(profile::strip_fwdslash_blocks(&polluted), original);
    assert_eq!(profile::parse_blocks(&polluted).len(), 2);
}

#[test]
fn strip_leaves_a_fenceless_profile_byte_exact() {
    let original = b"Set-StrictMode -Version 2\r\nWrite-Host hi\r\n";
    assert_eq!(profile::strip_fwdslash_blocks(original), original.to_vec());
}

#[test]
fn strip_restores_the_true_original_utf16le_with_bom() {
    let text = "Write-Host hi\r\n";
    let block = ps_block("C:\\m.psm1", true);
    let mut installed = vec![0xFF, 0xFE];
    installed.extend_from_slice(&profile::encode(text, profile::ProfileEncoding::Utf16Le));
    installed.extend_from_slice(&profile::encode(&block, profile::ProfileEncoding::Utf16Le));
    let mut expected = vec![0xFF, 0xFE];
    expected.extend_from_slice(&profile::encode(text, profile::ProfileEncoding::Utf16Le));
    assert_eq!(profile::strip_fwdslash_blocks(&installed), expected);
}

#[test]
fn parse_blocks_extracts_version_and_module() {
    let block = legacy_block(
        "0.0.1",
        "abc123",
        "C:\\FSW\\PowerShell\\0.0.1\\ForwardSlashWindows.psm1",
        true,
    );
    let blocks = profile::parse_blocks(block.as_bytes());
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks.first().map(|parsed| parsed.version.as_str()),
        Some("0.0.1")
    );
    assert_eq!(
        blocks.first().map(|parsed| parsed.transaction_id.as_str()),
        Some("abc123")
    );
    assert_eq!(
        blocks
            .first()
            .and_then(|parsed| parsed.module_path.as_deref()),
        Some("C:\\FSW\\PowerShell\\0.0.1\\ForwardSlashWindows.psm1")
    );
    assert!(blocks.first().is_some_and(profile::ParsedBlock::is_legacy));
}

/// A block written by a release before #127: the version and transaction id
/// still live in both fence lines. Every parser path has to keep finding these
/// so an existing install can be migrated and removed.
fn legacy_block(version: &str, id: &str, module: &str, original_non_empty: bool) -> String {
    let stable = ps_block(module, original_non_empty);
    stable
        .replace(
            profile::FENCE_OPEN,
            &format!("# >>> Forward Slash Windows {version} {id} >>>"),
        )
        .replace(
            profile::FENCE_CLOSE,
            &format!("# <<< Forward Slash Windows {version} {id} <<<"),
        )
}

/// The stable fence carries no version, so a block this build wrote parses with
/// an empty version and is never legacy (#127).
#[test]
fn the_stable_fence_parses_without_a_version() {
    let block = ps_block(
        "C:\\FSW\\PowerShell\\payload\\ForwardSlashWindows.psm1",
        true,
    );
    let blocks = profile::parse_blocks(block.as_bytes());
    assert_eq!(blocks.len(), 1);
    let parsed = blocks.first();
    assert_eq!(parsed.map(|block| block.version.as_str()), Some(""));
    assert_eq!(parsed.map(|block| block.transaction_id.as_str()), Some(""));
    assert_eq!(parsed.map(profile::ParsedBlock::is_legacy), Some(false));
}

/// Two releases produce the same bytes, which is what stops an upgrade from
/// touching the profile at all (#127).
#[test]
fn block_text_is_byte_identical_across_runs() {
    let module = r"C:\FSW\PowerShell\payload\ForwardSlashWindows.psm1";
    assert_eq!(ps_block(module, true), ps_block(module, true));
}

/// A legacy block still strips cleanly, so the migration restores the genuine
/// pre-fwdslash profile before writing the stable block (#127).
#[test]
fn a_legacy_block_still_strips_back_to_the_true_original() {
    let original = b"Write-Host hi\r\n".to_vec();
    let mut installed = original.clone();
    installed.extend_from_slice(legacy_block("0.0.7", "abc", "C:\\old\\m.psm1", true).as_bytes());
    assert_eq!(profile::strip_fwdslash_blocks(&installed), original);
}

#[test]
fn parse_and_strip_understand_the_old_one_line_import_format() {
    // Pre-#37 blocks carried a bare `Import-Module -Name '…'` line; the parser
    // still finds the module and the strip still removes them cleanly.
    let legacy = "# >>> Forward Slash Windows 0.0.1 old >>>\r\nImport-Module -Name 'C:\\old\\ForwardSlashWindows.psm1' -Global -Force\r\n# <<< Forward Slash Windows 0.0.1 old <<<\r\n";
    let blocks = profile::parse_blocks(legacy.as_bytes());
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks
            .first()
            .and_then(|parsed| parsed.module_path.as_deref()),
        Some("C:\\old\\ForwardSlashWindows.psm1")
    );
    assert_eq!(
        profile::strip_fwdslash_blocks(legacy.as_bytes()),
        [] as [u8; 0]
    );
}

/// Version staleness is the registry marker's job (#127); *content* staleness
/// is `matches_current` (#134). A stable fence can say neither on its own.
#[test]
fn classify_profile_ranks_orphan_over_duplicate_and_migration() {
    use profile::{BlockPresence, ProfileHealth};
    let present = BlockPresence {
        version: String::new(),
        module_present: true,
        matches_current: true,
    };
    let missing = BlockPresence {
        version: "0.0.1".to_string(),
        module_present: false,
        matches_current: true,
    };
    let legacy = BlockPresence {
        version: "0.0.7".to_string(),
        module_present: true,
        matches_current: false,
    };
    assert_eq!(profile::classify_profile(&[]), ProfileHealth::Clean);
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&present)),
        ProfileHealth::Healthy
    );
    assert_eq!(
        profile::classify_profile(&[present.clone(), missing]),
        ProfileHealth::Orphaned("0.0.1".to_string())
    );
    assert_eq!(
        profile::classify_profile(&[present.clone(), present.clone()]),
        ProfileHealth::Duplicated
    );
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&legacy)),
        ProfileHealth::MigrationPending("0.0.7".to_string())
    );
    // A stable block never goes stale by *version*, whatever this build's is.
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&present)),
        ProfileHealth::Healthy
    );
}

/// #134: the block's content changed but the fence, by #127 design, cannot say
/// so. Without this the whole lazy-stub change would ship and never reach a
/// machine that already has the adapter installed on the same version — it
/// would be classified `Healthy` and never rewritten.
#[test]
fn a_stable_block_whose_content_drifted_is_update_pending() {
    use profile::{BlockPresence, ProfileHealth};
    let drifted = BlockPresence {
        version: String::new(),
        module_present: true,
        matches_current: false,
    };
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&drifted)),
        ProfileHealth::UpdatePending
    );
    // A missing module still outranks drift: it is the only state that throws.
    let orphan = BlockPresence {
        version: String::new(),
        module_present: false,
        matches_current: false,
    };
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&orphan)),
        ProfileHealth::Orphaned(String::new())
    );
    // So does a legacy fence, which names the more specific repair.
    let legacy_drifted = BlockPresence {
        version: "0.0.7".to_string(),
        module_present: true,
        matches_current: false,
    };
    assert_eq!(
        profile::classify_profile(std::slice::from_ref(&legacy_drifted)),
        ProfileHealth::MigrationPending("0.0.7".to_string())
    );
}

/// The #127 property, pinned: an upgrade that does not change the block text
/// leaves the deployed block matching, so there is nothing to do and no
/// `Documents` write happens. This is the case that must stay free.
#[test]
fn an_unchanged_block_text_writes_nothing() {
    use profile::{BlockPresence, ProfileAction, ProfileHealth};
    let module = r"C:\FSW\PowerShell\payload\ForwardSlashWindows.psm1";
    // What "unchanged" means concretely: the same params render the same
    // region, so the comparison `inspect` makes comes out equal.
    let deployed = ps_block(module, true);
    let current = ps_block(module, false);
    assert!(
        deployed.ends_with(&current),
        "the fence-to-fence region is prefix-independent"
    );
    let matching = BlockPresence {
        version: String::new(),
        module_present: true,
        matches_current: true,
    };
    let health = profile::classify_profile(std::slice::from_ref(&matching));
    assert_eq!(health, ProfileHealth::Healthy);
    // Installed and healthy: nothing, for a user action and a sweep alike.
    for user_initiated in [true, false] {
        assert_eq!(
            profile::decide_profile_repair(&health, true, true, user_initiated),
            ProfileAction::Nothing
        );
    }
}

/// Drift needs a `Documents` write, and a background sweep may not make one
/// (#127). It must surface as `NeedsConfirmation`, exactly like a pending
/// migration, and be applied only on an explicit user action.
#[test]
fn a_background_sweep_never_rewrites_a_drifted_block() {
    use profile::{ProfileAction, ProfileHealth};
    // Background sweep: reported, not written.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::UpdatePending, true, true, false),
        ProfileAction::NeedsConfirmation
    );
    // Explicit user action: rewrite the block.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::UpdatePending, true, true, true),
        ProfileAction::WriteCurrentBlock
    );
    // Drifted, and the current module is gone too: a full redeploy.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::UpdatePending, true, false, true),
        ProfileAction::Reinstall
    );
    // Drifted but the marker is gone: it is a leftover, so strip it.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::UpdatePending, false, true, true),
        ProfileAction::RemoveBlocks
    );
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::UpdatePending, false, true, false),
        ProfileAction::NeedsConfirmation
    );
}

/// The comparison `inspect` performs, end to end through the parser: a profile
/// carrying the previous eager-import block parses to a region that is not the
/// current one, while a profile carrying this build's block parses to a region
/// that is.
#[test]
fn parse_blocks_recovers_the_region_that_drift_detection_compares() {
    let module = r"C:\FSW\PowerShell\payload\ForwardSlashWindows.psm1";
    let current_region = ps_block(module, false);

    // A profile holding exactly this build's block, after a real original.
    let mut installed = b"Write-Host hi
"
    .to_vec();
    installed.extend_from_slice(ps_block(module, true).as_bytes());
    let blocks = profile::parse_blocks(&installed);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks.first().map(|b| b.text.as_str()),
        Some(current_region.as_str()),
        "a current block's region must compare equal"
    );

    // The pre-#134 eager-import block: same stable fence, different body.
    let eager = format!(
        "{}\r\n$m = '{module}'\r\n$p = 'C:\\p'\r\n$a = ''\r\n$c = 'C:\\c'\r\nif (Test-Path -LiteralPath $m) {{ Import-Module -Name $m -Global -Force }}\r\n{}\r\n",
        profile::FENCE_OPEN,
        profile::FENCE_CLOSE
    );
    let drifted = profile::parse_blocks(eager.as_bytes());
    assert_eq!(drifted.len(), 1);
    assert_eq!(
        drifted.first().map(profile::ParsedBlock::is_legacy),
        Some(false),
        "the fence is the stable form"
    );
    assert_ne!(
        drifted.first().map(|b| b.text.as_str()),
        Some(current_region.as_str()),
        "an eager-import block must not compare equal to the stub block"
    );
    // And it still strips cleanly, so the rewrite restores the true original.
    assert_eq!(
        profile::strip_fwdslash_blocks(eager.as_bytes()),
        [] as [u8; 0]
    );
}

#[test]
fn decide_profile_repair_covers_the_matrix() {
    use profile::{ProfileAction, ProfileHealth};
    // Healthy: nothing when installed; a dangling leftover to remove otherwise.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Healthy, true, true, true),
        ProfileAction::Nothing
    );
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Healthy, false, true, true),
        ProfileAction::RemoveBlocks
    );
    // Orphan: write one current block when the module is there, reinstall when
    // it is missing, strip entirely when the marker is gone.
    let orphan = ProfileHealth::Orphaned("x".to_string());
    assert_eq!(
        profile::decide_profile_repair(&orphan, true, true, true),
        ProfileAction::WriteCurrentBlock
    );
    assert_eq!(
        profile::decide_profile_repair(&orphan, true, false, true),
        ProfileAction::Reinstall
    );
    assert_eq!(
        profile::decide_profile_repair(&orphan, false, true, true),
        ProfileAction::RemoveBlocks
    );
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Clean, false, false, true),
        ProfileAction::Nothing
    );
    // A legacy block is migrated on an explicit action.
    let legacy = ProfileHealth::MigrationPending("0.0.7".to_string());
    assert_eq!(
        profile::decide_profile_repair(&legacy, true, true, true),
        ProfileAction::WriteCurrentBlock
    );
}

/// The rule the silent-failure bug turned on (#127): a background sweep never
/// writes a file under `Documents`. Every verdict that would becomes
/// `NeedsConfirmation`; the ones that would not are unaffected.
#[test]
fn a_background_sweep_never_writes_a_profile() {
    use profile::{ProfileAction, ProfileHealth};
    for health in [
        ProfileHealth::MigrationPending("0.0.7".to_string()),
        ProfileHealth::Orphaned("0.0.7".to_string()),
        ProfileHealth::Duplicated,
        ProfileHealth::Clean,
    ] {
        assert_eq!(
            profile::decide_profile_repair(&health, true, true, false),
            ProfileAction::NeedsConfirmation,
            "{health:?}"
        );
    }
    // Removing a dangling block is a profile write too.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Healthy, false, true, false),
        ProfileAction::NeedsConfirmation
    );
    // And the states that change nothing stay silent.
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Healthy, true, true, false),
        ProfileAction::Nothing
    );
    assert_eq!(
        profile::decide_profile_repair(&ProfileHealth::Clean, false, false, false),
        ProfileAction::Nothing
    );
    assert!(!ProfileAction::NeedsConfirmation.writes_profile());
    assert!(!ProfileAction::Nothing.writes_profile());
}

/// A permission-denied file error must arrive as the Controlled Folder Access
/// explanation and carry the flag the CLI turns into its own exit code (#127).
#[test]
fn permission_denied_becomes_a_named_controlled_folder_access_failure() {
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let error = super::AdapterError::from(denied);
    assert!(error.is_blocked());
    assert!(error.to_string().contains("Controlled Folder Access"));
    // An ordinary failure keeps the old shape and does not claim a block.
    let missing = super::AdapterError::from(std::io::Error::from(std::io::ErrorKind::NotFound));
    assert!(!missing.is_blocked());
}

/// The rename-aside leftovers both adapters strand, and the live directories
/// that must survive the prune (#127).
#[test]
fn removing_and_staging_leftovers_are_prunable_but_live_payloads_are_not() {
    use super::is_prunable_leftover;
    for name in [
        "cmd.removing-1a2b-3c",
        "cmd.rollback-99-1",
        ".cmd-staging-1a2b-3c",
        ".cmd-rollback-1a2b-3c",
        ".powershell-staging-1a2b-3c",
    ] {
        assert!(is_prunable_leftover(name, false), "{name}");
    }
    for name in [
        "payload.removing-1a2b-3c",
        "payload.staging-7",
        "0.0.7.staging-3",
    ] {
        assert!(is_prunable_leftover(name, true), "{name}");
    }
    // The live payloads, the state tree, and a legacy version directory stay.
    for name in ["cmd", "PowerShell", "update", "cmd.removing-"] {
        assert!(!is_prunable_leftover(name, false), "{name}");
    }
    for name in ["payload", "state", "0.0.7", ".removing-x"] {
        assert!(!is_prunable_leftover(name, true), "{name}");
    }
}

// ---------------------------------------------------------------------------
// state.rs — cmd AutoRun own-hook strip + product-presence probe (#37)
// ---------------------------------------------------------------------------

#[test]
fn strip_fwdslash_autorun_recovers_the_true_third_party_value() {
    let hook = "call \"C:\\Users\\me\\AppData\\Local\\ForwardSlashWindows\\cmd\\fsw-autorun.cmd\"";
    // The MSIX-leftover case: an AutoRun that is purely our own hook.
    assert_eq!(state::strip_fwdslash_autorun(hook), "");
    assert_eq!(
        state::strip_fwdslash_autorun(&format!("echo hi & {hook}")),
        "echo hi"
    );
    assert_eq!(
        state::strip_fwdslash_autorun(&format!("{hook} & echo hi")),
        "echo hi"
    );
    // A doubled install (`call fsw & call fsw`) strips to nothing.
    assert_eq!(
        state::strip_fwdslash_autorun(&format!("{hook} & {hook}")),
        ""
    );
    // A third-party value that itself contains ` & ` survives intact.
    assert_eq!(
        state::strip_fwdslash_autorun(&format!("echo a & echo b & {hook}")),
        "echo a & echo b"
    );
    assert_eq!(state::strip_fwdslash_autorun("echo hi"), "echo hi");
}

#[test]
fn a_refused_uninstall_still_strips_only_our_own_autorun_segment() {
    // The bug this closes (#37): the transactional uninstall REFUSES when a
    // third party edited AutoRun after we installed, which used to leave our
    // `call "…fsw-autorun.cmd"` pointing at a script the self-clean then
    // deleted — a "system cannot find the path specified" on every cmd start.
    let hook = "call \"C:\\Users\\me\\AppData\\Local\\ForwardSlashWindows\\cmd\\fsw-autorun.cmd\"";
    let original = "echo hi";
    let installed = state::installed_autorun(original, hook);
    let tampered = format!("{installed} & echo later");

    // The refusal still stands...
    assert_eq!(
        state::judge_autorun(true, &tampered, &installed, original),
        state::AutorunVerdict::Changed
    );
    // ...but stripping removes only our segment and keeps both third-party
    // parts byte-for-byte, leaving nothing that references the deleted script.
    let stripped = state::strip_fwdslash_autorun(&tampered);
    assert_eq!(stripped, "echo hi & echo later");
    assert!(!state::autorun_references_fwdslash(&stripped));
    // Idempotent: stripping an already-clean value changes nothing.
    assert_eq!(state::strip_fwdslash_autorun(&stripped), stripped);
}

#[test]
fn autorun_reference_and_path_helpers() {
    let hook = "call \"C:\\x\\ForwardSlashWindows\\cmd\\fsw-autorun.cmd\"";
    assert!(state::autorun_references_fwdslash(&format!(
        "echo hi & {hook}"
    )));
    assert!(!state::autorun_references_fwdslash("echo hi"));
    assert_eq!(
        state::fwdslash_autorun_path(hook).as_deref(),
        Some("C:\\x\\ForwardSlashWindows\\cmd\\fsw-autorun.cmd")
    );
    assert_eq!(state::fwdslash_autorun_path("echo hi"), None);
}

#[test]
fn autorun_parser_preserves_quoted_and_caret_escaped_separators() {
    let path = r"C:\Users\Mike & Jane\AppData\Local\ForwardSlashWindows\cmd\fsw-autorun.cmd";
    let hook = format!("call \"{path}\"");
    let original = r#"echo "left & right" & echo escaped ^& text"#;
    let installed = state::installed_autorun(original, &hook);
    assert!(state::autorun_references_fwdslash(&installed));
    assert_eq!(
        state::fwdslash_autorun_path(&installed).as_deref(),
        Some(path)
    );
    assert_eq!(state::strip_fwdslash_autorun(&installed), original);
    assert_eq!(
        state::strip_fwdslash_autorun(&format!("{hook} & {original}")),
        original
    );
}

#[test]
fn edited_fences_preserve_separators_between_user_lines_and_at_eof() {
    for newline in ["\r\n", "\n", "\r"] {
        let block = format!(
            "# >>> Forward Slash Windows >>>{newline}edited body{newline}# <<< Forward Slash Windows <<<{newline}"
        );
        let middle = format!("Write-Host before{newline}{block}Write-Host after{newline}");
        assert_eq!(
            profile::strip_fwdslash_blocks(middle.as_bytes()),
            format!("Write-Host before{newline}Write-Host after{newline}").as_bytes()
        );
        let end = format!("Write-Host before{newline}{block}");
        assert_eq!(
            profile::strip_fwdslash_blocks(end.as_bytes()),
            format!("Write-Host before{newline}").as_bytes()
        );
    }
}

#[test]
fn product_confirmed_gone_requires_both_checks_absent() {
    assert!(state::product_confirmed_gone(false, false));
    assert!(!state::product_confirmed_gone(true, false));
    assert!(!state::product_confirmed_gone(false, true));
    assert!(!state::product_confirmed_gone(true, true));
}

// ---------------------------------------------------------------------------
// mod.rs — deferred payload delete + blocked-write classification (#37)
// ---------------------------------------------------------------------------

#[test]
fn task_start_time_formats_and_wraps_at_midnight() {
    assert_eq!(super::task_start_time(9, 5), "09:06");
    assert_eq!(super::task_start_time(0, 0), "00:01");
    // Two-digit padding on both fields.
    assert_eq!(super::task_start_time(13, 0), "13:01");
    // Minute rollover into the next hour.
    assert_eq!(super::task_start_time(9, 59), "10:00");
    // Midnight wrap must stay a valid HH:MM rather than "24:00".
    assert_eq!(super::task_start_time(23, 59), "00:00");
}

#[test]
fn cleanup_script_quotes_every_path_and_self_destructs() {
    use std::path::Path;

    let dir = Path::new(r"C:\Users\a b\AppData\Local\ForwardSlashWindows\.orphan-cleanup-ab-cd");
    let ping = Path::new(r"C:\Windows\System32\ping.exe");
    let schtasks = Path::new(r"C:\Windows\System32\schtasks.exe");
    let body = super::cleanup_script_body(dir, super::CLEANUP_TASK_NAME, ping, schtasks)
        .unwrap_or_else(|| panic!("safe cleanup paths"));
    // The payload path is quoted, so a space in the profile name is safe.
    assert!(!body.contains(&format!("rd /s /q \"{}\"\r\n", dir.display())));
    assert!(body.contains(&format!("rd /s /q \"{}\\cmd\"\r\n", dir.display())));
    assert!(body.contains(&format!("rd /s /q \"{}\\PowerShell\"\r\n", dir.display())));
    assert!(!body.contains('*'));
    assert!(body.contains(".orphan-cleanup-ab-cd"));
    assert!(!body.contains(&format!("rd /s /q \"{}\\update\"", dir.display())));
    // It waits for the launching process to exit before deleting.
    assert!(body.contains("\"C:\\Windows\\System32\\ping.exe\" -n 3 127.0.0.1 >nul\r\n"));
    // ...then removes the task and itself, so nothing accumulates.
    assert!(body.contains(&format!(
        "\"C:\\Windows\\System32\\schtasks.exe\" /delete /tn \"{}\" /f",
        super::CLEANUP_TASK_NAME
    )));
    assert!(body.contains("del /q \"%~f0\""));
    assert!(body.starts_with("@echo off\r\n"));
}

#[test]
fn cleanup_task_args_pass_the_script_as_a_bare_quoted_path() {
    let args = super::cleanup_task_args(
        super::CLEANUP_TASK_NAME,
        r"C:\Users\a b\AppData\Local\Temp\fwdslash-orphan-cleanup.cmd",
        "09:06",
    );
    assert_eq!(
        args,
        vec![
            "/create",
            "/tn",
            "fwdslash-orphan-cleanup",
            "/sc",
            "once",
            "/st",
            "09:06",
            "/f",
            "/tr",
            r"C:\Users\a b\AppData\Local\Temp\fwdslash-orphan-cleanup.cmd",
        ]
    );
    // A fixed task name, so repeated self-cleans overwrite one task under /f
    // rather than accumulating one per run.
    assert_ne!(super::CLEANUP_TASK_NAME, "");
    // /tr carries no embedded command line, so schtasks' quoting cannot bite.
    assert!(!args.iter().any(|argument| argument.contains(" & ")));
}

#[cfg(windows)]
#[test]
fn only_the_payload_tree_is_ever_deletable() {
    use std::path::Path;

    let local = Path::new(r"C:\Users\me\AppData\Local");
    assert!(super::is_payload_tree(
        &local.join("ForwardSlashWindows"),
        local
    ));
    // Anything else — a parent, a sibling, a subdirectory — is refused.
    assert!(!super::is_payload_tree(local, local));
    assert!(!super::is_payload_tree(&local.join("Packages"), local));
    assert!(!super::is_payload_tree(
        &local.join("ForwardSlashWindows").join("cmd"),
        local
    ));
    assert!(!super::is_payload_tree(Path::new(r"C:\"), local));
}

#[test]
fn blocked_write_classification_covers_the_cfa_not_found_case() {
    // Access denied is a block whether or not the folder is there.
    assert!(super::looks_like_blocked_write(
        "file operation failed (Access is denied. (os error 5))",
        false
    ));
    assert!(super::looks_like_blocked_write("os error 5", true));
    // The #37 case: Controlled Folder Access surfaced the blocked profile
    // write as ERROR_FILE_NOT_FOUND, and the folder does exist.
    assert!(super::looks_like_blocked_write(
        "file operation failed (The system cannot find the file specified. (os error 2))",
        true
    ));
    // ...but a genuinely missing folder is not a CFA block.
    assert!(!super::looks_like_blocked_write(
        "file operation failed (The system cannot find the file specified. (os error 2))",
        false
    ));
    // Unrelated failures stay unexplained.
    assert!(!super::looks_like_blocked_write(
        "file operation failed (The disk is full. (os error 112))",
        true
    ));
}

// ---------------------------------------------------------------------------
// state.rs — execution policy (#45)
// ---------------------------------------------------------------------------

#[test]
fn execution_policy_parses_every_documented_name_case_insensitively() {
    use state::ExecutionPolicy as Policy;
    for (text, expected) in [
        ("Restricted", Policy::Restricted),
        ("restricted", Policy::Restricted),
        ("  RESTRICTED\r\n", Policy::Restricted),
        ("Undefined", Policy::Undefined),
        ("AllSigned", Policy::AllSigned),
        ("allsigned", Policy::AllSigned),
        ("RemoteSigned", Policy::RemoteSigned),
        ("remotesigned ", Policy::RemoteSigned),
        ("Unrestricted", Policy::Unrestricted),
        ("Bypass", Policy::Bypass),
        ("", Policy::Unrecognized),
        ("Eingeschränkt", Policy::Unrecognized),
        ("MachineSomethingNew", Policy::Unrecognized),
    ] {
        assert_eq!(state::parse_execution_policy(text), expected, "{text:?}");
    }
}

#[test]
fn only_restricted_undefined_and_allsigned_block() {
    for edition in [
        state::Edition::WindowsPowerShell,
        state::Edition::PowerShell,
    ] {
        for blocking in ["Restricted", "Undefined", "AllSigned"] {
            assert!(
                state::classify_execution_policy(edition, blocking).is_blocked(),
                "{edition:?} {blocking}"
            );
        }
        for allowed in ["RemoteSigned", "Unrestricted", "Bypass"] {
            assert_eq!(
                state::classify_execution_policy(edition, allowed),
                state::PolicyVerdict::Allowed { note: None },
                "{edition:?} {allowed}"
            );
        }
    }
}

#[test]
fn an_unknown_policy_never_blocks_but_is_noted() {
    let verdict =
        state::classify_execution_policy(state::Edition::WindowsPowerShell, "Whatever\r\n");
    assert!(!verdict.is_blocked());
    let note = match &verdict {
        state::PolicyVerdict::Allowed { note } => note.clone().unwrap_or_default(),
        state::PolicyVerdict::Blocked(_) => String::new(),
    };
    assert!(
        note.contains("unrecognized execution policy 'Whatever'"),
        "{note}"
    );
}

#[test]
fn the_remedy_names_the_edition_that_owns_the_policy() {
    let windows = state::classify_execution_policy(state::Edition::WindowsPowerShell, "Restricted");
    let seven = state::classify_execution_policy(state::Edition::PowerShell, "Restricted");
    let windows = windows
        .blocked()
        .map_or_default(|block| block.remedy.clone());
    let seven = seven.blocked().map_or_default(|block| block.remedy.clone());
    assert!(
        windows.contains("Run this in Windows PowerShell,"),
        "{windows}"
    );
    assert!(
        seven.contains("Run this in PowerShell 7 (pwsh),"),
        "{seven}"
    );
    // Both point at the same one-line fix, ending in a copyable command.
    for remedy in [&windows, &seven] {
        assert!(remedy.ends_with(state::REMOTE_SIGNED_COMMAND), "{remedy}");
    }
}

#[test]
fn the_preflight_error_names_edition_policy_remedy_and_that_nothing_changed() {
    let verdict = state::classify_execution_policy(state::Edition::WindowsPowerShell, "Restricted");
    let block = verdict.blocked().cloned().unwrap_or(state::PolicyBlock {
        reason: String::new(),
        remedy: String::new(),
    });
    assert_eq!(
        state::policy_install_error(&block),
        "Windows PowerShell's execution policy is Restricted, so the profile the adapter installs \
         can never load. Nothing was changed. Run this in Windows PowerShell, then enable the \
         adapter again: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned"
    );
}

#[test]
fn undefined_explains_that_it_means_restricted() {
    let verdict = state::classify_execution_policy(state::Edition::WindowsPowerShell, "Undefined");
    let text = verdict
        .blocked()
        .map_or_default(state::policy_install_error);
    assert!(
        text.contains("is Undefined, which is treated as Restricted"),
        "{text}"
    );
}

#[test]
fn allsigned_says_the_adapter_is_unsupported_and_why() {
    let verdict = state::classify_execution_policy(state::Edition::PowerShell, "AllSigned");
    let text = verdict
        .blocked()
        .map_or_default(state::policy_install_error);
    assert!(text.contains("does not support"), "{text}");
    // Signing the shipped module cannot help: the user's own profile is the
    // file that would need a signature.
    assert!(text.contains("your own profile.ps1"), "{text}");
}

#[test]
fn the_exit_42_rewrite_keeps_the_rollback_clause() {
    let verdict = state::classify_execution_policy(state::Edition::WindowsPowerShell, "Restricted");
    let block = verdict.blocked().cloned().unwrap_or(state::PolicyBlock {
        reason: String::new(),
        remedy: String::new(),
    });
    let text = state::policy_verify_error(&block);
    assert!(
        text.starts_with("Windows PowerShell's execution policy is Restricted,"),
        "{text}"
    );
    assert!(text.contains("The installation was rolled back."), "{text}");
    assert!(text.ends_with(state::REMOTE_SIGNED_COMMAND), "{text}");
    // The generic "did not load the ... adapter" wording is replaced, not
    // appended to.
    assert!(!text.contains("did not load"), "{text}");
}

#[test]
fn the_health_line_says_blocked_by_execution_policy() {
    let verdict = state::classify_execution_policy(state::Edition::WindowsPowerShell, "Restricted");
    let line = state::policy_health_status("Restricted\r\n", &verdict);
    assert!(
        line.starts_with("Restricted — blocked by execution policy: "),
        "{line}"
    );
    let ok = state::classify_execution_policy(state::Edition::WindowsPowerShell, "RemoteSigned");
    assert_eq!(
        state::policy_health_status("RemoteSigned\r\n", &ok),
        "RemoteSigned"
    );
}

#[test]
fn integrations_json_appends_policy_fields_without_renaming_any() {
    assert_eq!(
        crate::policy_json_fields(
            "windowsPowerShell",
            "Restricted",
            true,
            "Run this in Windows PowerShell, then enable the adapter again: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned"
        ),
        ",\"windowsPowerShellExecutionPolicy\":\"Restricted\",\"windowsPowerShellPolicyBlocked\":true,\
         \"windowsPowerShellPolicyRemedy\":\"Run this in Windows PowerShell, then enable the adapter again: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned\""
    );
    // An edition that could not be asked reports empty, never absent.
    assert_eq!(
        crate::policy_json_fields("powerShell7", "", false, ""),
        ",\"powerShell7ExecutionPolicy\":\"\",\"powerShell7PolicyBlocked\":false,\"powerShell7PolicyRemedy\":\"\""
    );
    // Anything a shell could print stays valid JSON.
    assert_eq!(
        crate::policy_json_fields("powerShell7", "we\"ird\\", false, ""),
        ",\"powerShell7ExecutionPolicy\":\"we\\\"ird\\\\\",\"powerShell7PolicyBlocked\":false,\"powerShell7PolicyRemedy\":\"\""
    );
}

#[test]
fn find_subslice_locations() {
    assert_eq!(profile::find_subslice(b"abcdef", b"cd"), Some(2));
    assert_eq!(profile::find_subslice(b"abcdef", b"ab"), Some(0));
    assert_eq!(profile::find_subslice(b"abcdef", b"ef"), Some(4));
    assert_eq!(profile::find_subslice(b"abc", b"abcd"), None);
    assert_eq!(profile::find_subslice(b"abc", b""), None);
    assert_eq!(profile::find_subslice(b"aaa", b"aa"), Some(0));
}

#[test]
fn remove_block_excises_exactly_one_occurrence() {
    assert_eq!(
        profile::remove_block(b"head BLOCK tail", b"BLOCK").as_deref(),
        Some(b"head  tail".as_slice())
    );
    assert_eq!(
        profile::remove_block(b"BLOCK", b"BLOCK").as_deref(),
        Some(&[][..])
    );
    assert_eq!(profile::remove_block(b"no match", b"BLOCK"), None);
}

#[test]
fn emptied_profile_deleted_only_without_an_original() {
    assert!(profile::should_delete_profile(0, false));
    assert!(!profile::should_delete_profile(0, true));
    assert!(!profile::should_delete_profile(10, false));
}

#[test]
fn base64_utf16le_matches_known_vectors() {
    assert_eq!(profile::base64_utf16le(""), "");
    assert_eq!(
        profile::base64_utf16le("foobar"),
        "ZgBvAG8AYgBhAHIA", // "foobar" as UTF-16LE: 12 bytes, no padding
        "sanity vector for the hand-rolled encoder"
    );
    assert!(profile::base64_utf16le("a").ends_with('='));
    assert!(profile::base64_utf16le("ab").ends_with('='));
    // Must decode back to the original UTF-16LE bytes.
    let text = "Get-Alias -Name dir";
    let encoded = profile::base64_utf16le(text);
    let decoded: Vec<u8> = {
        // Minimal decoder for verification only.
        fn value_of(byte: u8) -> Option<u32> {
            match byte {
                b'A'..=b'Z' => Some(u32::from(byte - b'A')),
                b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
                b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let mut bytes = Vec::new();
        let mut buffer = 0u32;
        let mut bits = 0u32;
        for byte in encoded.bytes() {
            if byte == b'=' {
                break;
            }
            let Some(value) = value_of(byte) else {
                continue;
            };
            buffer = (buffer << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                let value = (buffer >> bits) & u32::from(u8::MAX);
                bytes.push(u8::try_from(value).unwrap_or_default());
            }
        }
        bytes
    };
    let expected: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(decoded, expected);
}

#[cfg(windows)]
#[test]
fn real_make_dir_and_copy_file_handle_spaces_and_metacharacters() {
    let base = std::env::temp_dir().join(format!("fsw-cmd-test-{}", super::new_transaction_id()));
    let target_dir = base.join("dir with spaces & ampersand").join("PowerShell");
    let source_dir = base.join("src with spaces & ampersand");
    let source_file = source_dir.join("payload.bin");
    let payload = b"before-eof\x1aafter-eof\r\n";

    let make_src = super::real_make_dir(&source_dir);
    assert!(
        make_src.is_ok(),
        "real_make_dir source failed: {make_src:?}"
    );
    let make_dst = super::real_make_dir(&target_dir);
    assert!(
        make_dst.is_ok(),
        "real_make_dir target failed: {make_dst:?}"
    );
    assert!(target_dir.is_dir());

    let wrote = std::fs::write(&source_file, payload);
    assert!(wrote.is_ok(), "write source failed: {wrote:?}");

    let copied = super::real_copy_file(&source_file, &target_dir);
    assert!(copied.is_ok(), "real_copy_file failed: {copied:?}");

    let read_back = std::fs::read(target_dir.join("payload.bin"));
    let _ = std::fs::remove_dir_all(&base);
    let Ok(bytes) = read_back else {
        panic!("could not read copied payload: {read_back:?}");
    };
    assert_eq!(bytes, payload);
}
