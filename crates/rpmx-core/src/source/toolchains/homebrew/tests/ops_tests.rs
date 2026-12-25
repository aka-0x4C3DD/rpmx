//! Unit tests for `Homebrew` input validation, operation translation, and runner doubles.

use std::cell::RefCell;
use std::collections::VecDeque;

use crate::adapter::{
    BackendError, CommandOptions, CommandOutput, CommandRequest, CommandRunner, MutatingOp,
};

use super::ops::{prepare_homebrew_op, unsupported_homebrew_op_error};
use super::validate::{
    canonical_formula_key, canonical_tap_id, validate_formula_name, validate_optional_tap_url,
    validate_tap_name,
};

/// Recorded stub subprocess response paired with its expected executable name.
pub(super) struct MockCall {
    /// Expected command executable string.
    program: &'static str,
    /// Canned output returned to the provider.
    output: Result<CommandOutput, BackendError>,
}

/// Minimal sequential [`CommandRunner`] double for unit-testing [`super::HomebrewProvider`].
pub(super) struct StubRunner {
    /// Remaining canned responses popped in `FIFO` order.
    queue: RefCell<VecDeque<MockCall>>,
    /// Captured subprocess invocation descriptors.
    pub(super) calls: RefCell<Vec<CommandRequest>>,
    /// Captured per-invocation [`CommandOptions`].
    pub(super) options: RefCell<Vec<CommandOptions>>,
}

impl StubRunner {
    /// Creates a new [`StubRunner`] seeded with expected calls.
    pub(super) fn new(calls: Vec<MockCall>) -> Self {
        Self {
            queue: RefCell::new(VecDeque::from(calls)),
            calls: RefCell::new(Vec::new()),
            options: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for StubRunner {
    /// Delegates to `run_with_options` with default [`CommandOptions`].
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.run_with_options(req, &CommandOptions::default())
    }

    /// Asserts zero elevation, records call and options, and replays the next stubbed output.
    fn run_with_options(
        &self,
        req: &CommandRequest,
        opts: &CommandOptions,
    ) -> Result<CommandOutput, BackendError> {
        assert!(!req.elevate, "Homebrew must never request pkexec elevation");
        self.calls.borrow_mut().push(req.clone());
        self.options.borrow_mut().push(opts.clone());
        let next = self
            .queue
            .borrow_mut()
            .pop_front()
            .expect("unexpected subprocess invocation");
        assert_eq!(req.program, next.program);
        next.output
    }
}

/// Builds a zero-exit [`MockCall`] carrying `stdout`.
pub(super) fn ok_call(program: &'static str, stdout: &str) -> MockCall {
    MockCall {
        program,
        output: Ok(CommandOutput {
            exit_code: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }),
    }
}

/// Builds a failing [`MockCall`] carrying `exit_code` and `stderr`.
pub(super) fn fail_call(program: &'static str, exit_code: i32, stderr: &str) -> MockCall {
    MockCall {
        program,
        output: Ok(CommandOutput {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }),
    }
}

/// Verifies `validate_formula_name` enforces length, character, tap, and flag guards.
#[test]
fn validates_formula_identifiers() {
    let goods = [
        "  ripgrep  ",
        "python@3.13",
        "gtk+3",
        "foo_bar",
        "oven-sh/bun/bun",
    ];
    assert!(
        goods
            .into_iter()
            .all(|g| validate_formula_name(g).as_deref() == Ok(g.trim()))
    );
    let bads = [
        "",
        "   ",
        "-f",
        "--cask",
        "../jq",
        "a..b",
        "foo bar",
        "homebrew/core",
        "-bad/tap/pkg",
        "owner/-bad/pkg",
        "owner/tap/-bad",
    ];
    assert!(bads.into_iter().all(|b| validate_formula_name(b).is_err()));
    assert!(validate_formula_name(&"a".repeat(128)).is_ok());
    assert!(validate_formula_name(&"a".repeat(129)).is_err());
    assert!(
        validate_formula_name("homebrew/core")
            .unwrap_err()
            .to_string()
            .contains("looks like a tap")
    );
    assert!(
        validate_formula_name("-bad/tap")
            .unwrap_err()
            .to_string()
            .contains("invalid Homebrew formula")
    );
}

/// Verifies `validate_tap_name` normalizes `owner/repo` and rejects malformed tap specs.
#[test]
fn validates_tap_names() {
    assert_eq!(validate_tap_name("  Oven-Sh/Bun  ").unwrap(), "oven-sh/bun");
    let bads = ["", "noslash", "-bad/tap", "owner/-bad", "a/b/c", "../x"];
    assert!(bads.into_iter().all(|b| validate_tap_name(b).is_err()));
}

/// Verifies custom tap `HTTPS` `URL` validation rejects empty, credentialed, malformed, and spaced inputs.
#[test]
fn validates_optional_tap_urls() {
    assert_eq!(validate_optional_tap_url(None).unwrap(), None);
    for bad in [
        "",
        "   ",
        "https://",
        "https:///repo",
        "https://user:token@github.com/x/homebrew-y",
        "https://-bad.host/repo",
        "https://example.com/a b",
        "https://example.com/a\x00b",
        "http://insecure.invalid/repo",
    ] {
        assert!(validate_optional_tap_url(Some(bad)).is_err(), "{bad:?}");
    }
    assert!(
        validate_optional_tap_url(Some("https://user@host/repo"))
            .unwrap_err()
            .to_string()
            .contains("without credentials")
    );
    assert_eq!(
        validate_optional_tap_url(Some("  https://github.com/oven-sh/homebrew-bun  "))
            .unwrap()
            .as_deref(),
        Some("https://github.com/oven-sh/homebrew-bun")
    );
    assert_eq!(
        validate_optional_tap_url(Some("https://github.com/owner/@tap/repo"))
            .unwrap()
            .as_deref(),
        Some("https://github.com/owner/@tap/repo")
    );
    assert_eq!(
        validate_optional_tap_url(Some("https://example.com/tap?q=@v#frag"))
            .unwrap()
            .as_deref(),
        Some("https://example.com/tap?q=@v#frag")
    );
}

/// Verifies canonical tap and formula key normalization strips `homebrew-` and `homebrew/core/`.
#[test]
fn normalizes_canonical_tap_ids_and_formula_keys() {
    assert_eq!(canonical_tap_id("  Oven-Sh/Homebrew-Bun  "), "oven-sh/bun");
    assert_eq!(canonical_tap_id("oven-sh/bun"), "oven-sh/bun");
    assert_eq!(canonical_tap_id("homebrew/homebrew-core"), "homebrew/core");
    assert_eq!(canonical_tap_id("plain"), "plain");
    assert_eq!(canonical_formula_key("  JQ  "), "jq");
    assert_eq!(canonical_formula_key("homebrew/core/JQ"), "jq");
    assert_eq!(canonical_formula_key("homebrew/homebrew-core/jq"), "jq");
    assert_eq!(
        canonical_formula_key("oven-sh/homebrew-bun/JQ"),
        "oven-sh/bun/jq"
    );
    assert_eq!(canonical_formula_key("oven-sh/bun/jq"), "oven-sh/bun/jq");
}

/// Verifies `prepare_homebrew_op` builds update args and enforces offline blocks.
#[test]
fn prepares_update_ops_and_enforces_offline_blocks() {
    let inst = vec![("bat".into(), "0.24".into()), ("jq".into(), "1.7".into())];
    let blocked = [
        MutatingOp::Install {
            target: "jq".into(),
        },
        MutatingOp::Update { pkg: None },
        MutatingOp::SourceAdd {
            name: "a/b".into(),
            uri: None,
        },
    ];
    assert!(
        blocked
            .into_iter()
            .all(|op| prepare_homebrew_op(&op, true, &inst).is_err())
    );
    let bulk = prepare_homebrew_op(&MutatingOp::Update { pkg: None }, false, &inst).unwrap();
    assert_eq!(
        bulk.dry_run_args().unwrap(),
        vec!["upgrade", "--dry-run", "--formula", "--", "bat", "jq"]
    );
    assert_eq!(
        bulk.apply_args(),
        vec!["upgrade", "--formula", "--", "bat", "jq"]
    );
    let single_ok = MutatingOp::Update {
        pkg: Some("jq".into()),
    };
    let single_bad = MutatingOp::Update {
        pkg: Some("-bad".into()),
    };
    let single = prepare_homebrew_op(&single_ok, false, &inst).unwrap();
    assert_eq!(
        single.apply_args(),
        vec!["upgrade", "--formula", "--", "jq"]
    );
    assert!(prepare_homebrew_op(&single_bad, false, &inst).is_err());
}

/// Verifies `prepare_homebrew_op` checks installed formulas before preparing removal.
#[test]
fn prepares_remove_op_and_checks_installed_formula() {
    let inst = vec![("bat".into(), "0.24".into()), ("jq".into(), "1.7".into())];
    let rm = prepare_homebrew_op(
        &MutatingOp::Remove {
            pkg: "oven-sh/bun/JQ".into(),
            delete_data: false,
        },
        true,
        &inst,
    )
    .unwrap();
    assert_eq!(rm.dry_run_args(), None);
    assert_eq!(
        rm.apply_args(),
        vec!["uninstall", "--formula", "--", "oven-sh/bun/JQ"]
    );
    let missing_rm = prepare_homebrew_op(
        &MutatingOp::Remove {
            pkg: "missing".into(),
            delete_data: false,
        },
        true,
        &inst,
    );
    assert!(matches!(
        missing_rm,
        Err(BackendError::NotFound(ref msg)) if msg == "Homebrew formula `missing` is not installed"
    ));
}

/// Verifies `prepare_homebrew_op` builds valid `tap` and `untap` `CLI` arguments with `--`.
#[test]
fn prepares_valid_tap_and_untap_ops() {
    let tap_with_url = MutatingOp::SourceAdd {
        name: "A/B".into(),
        uri: Some("https://x.y/z".into()),
    };
    let tap = prepare_homebrew_op(&tap_with_url, false, &[]).unwrap();
    assert_eq!(tap.dry_run_args(), None);
    assert_eq!(tap.apply_args(), vec!["tap", "--", "a/b", "https://x.y/z"]);

    let tap_plain = prepare_homebrew_op(
        &MutatingOp::SourceAdd {
            name: "A/B".into(),
            uri: None,
        },
        false,
        &[],
    )
    .unwrap();
    assert_eq!(tap_plain.apply_args(), vec!["tap", "--", "a/b"]);

    let untap =
        prepare_homebrew_op(&MutatingOp::SourceRemove { name: "A/B".into() }, true, &[]).unwrap();
    assert_eq!(untap.dry_run_args(), None);
    assert_eq!(untap.apply_args(), vec!["untap", "--", "a/b"]);
}

/// Verifies `prepare_homebrew_op` rejects empty bulk update, `homebrew/core` `untap`, and unsupported ops.
#[test]
fn rejects_unsupported_ops_and_core_untap() {
    assert!(prepare_homebrew_op(&MutatingOp::Update { pkg: None }, false, &[]).is_err());
    assert!(
        prepare_homebrew_op(
            &MutatingOp::SourceRemove {
                name: "homebrew/core".into()
            },
            false,
            &[]
        )
        .is_err()
    );
    let del_data = MutatingOp::Remove {
        pkg: "jq".into(),
        delete_data: true,
    };
    assert!(
        prepare_homebrew_op(&del_data, false, &[])
            .unwrap_err()
            .to_string()
            .contains("--delete-data")
    );
    assert!(
        prepare_homebrew_op(&MutatingOp::Upgrade, false, &[])
            .unwrap_err()
            .to_string()
            .contains("update --from homebrew")
    );
    let dis = MutatingOp::SourceDisable { name: "a/b".into() };
    assert!(
        prepare_homebrew_op(&dis, false, &[])
            .unwrap_err()
            .to_string()
            .contains("disabled in place")
    );
    let rb = MutatingOp::Rollback { tx_id: None };
    assert!(
        prepare_homebrew_op(&rb, false, &[])
            .unwrap_err()
            .to_string()
            .contains("rollback")
    );
}

#[test]
fn rejects_unsupported_generic_homebrew_install_error() {
    let generic = unsupported_homebrew_op_error(&MutatingOp::Install {
        target: "jq".into(),
    });
    assert!(
        generic
            .to_string()
            .contains("unsupported Homebrew operation")
    );
}
