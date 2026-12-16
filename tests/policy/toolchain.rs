use crate::cargo_deps::parse_cargo_toml;
use crate::lexer::{assert_no_violations, read_repo_file, repo_root};

// ---------------------------------------------------------------------------
// Toolchain pinning: Cargo.toml rust-version == CI/Release RUST_TOOLCHAIN
// ---------------------------------------------------------------------------

fn strip_yaml_inline_comment(val: &str) -> &str {
    let bytes = val.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    in_quote = None;
                }
            }
            Some(_) => {}
            None => {
                if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                    return val[..i].trim_end();
                }
            }
        }
        i += 1;
    }
    val.trim_end()
}

fn unquote_yaml_scalar(val: &str) -> String {
    let trimmed = strip_yaml_inline_comment(val.trim());
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner.to_string();
    }
    trimmed.to_string()
}

fn extract_yaml_rust_toolchain_pins(yaml: &str) -> Vec<(usize, String)> {
    let mut pins = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;

    for (idx, raw_line) in yaml.lines().enumerate() {
        let line_no = idx + 1;
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let trimmed = raw_line.trim_start();

        if let Some(parent_indent) = block_scalar_indent {
            if trimmed.is_empty() || indent > parent_indent {
                continue;
            }
            block_scalar_indent = None;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some((key, rest)) = trimmed.split_once(':') {
            let rest_no_comment = strip_yaml_inline_comment(rest.trim());
            if matches!(rest_no_comment, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
                block_scalar_indent = Some(indent);
                continue;
            }
            if key.trim() == "RUST_TOOLCHAIN" {
                pins.push((line_no, unquote_yaml_scalar(rest)));
            }
        }
    }
    pins
}

fn check_toolchain_version_pinning(cargo_toml: &str, workflows: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    let parsed = parse_cargo_toml(cargo_toml);
    let Some((_, rust_version)) = parsed.rust_version else {
        violations.push("Cargo.toml:1: missing `[package] rust-version` pin".to_string());
        return violations;
    };

    for &(wf_path, wf_src) in workflows {
        let pins = extract_yaml_rust_toolchain_pins(wf_src);
        if pins.is_empty() {
            violations.push(format!(
                "{wf_path}:1: missing `RUST_TOOLCHAIN` pin matching Cargo.toml `rust-version` (`{rust_version}`)"
            ));
            continue;
        }
        for (line, pin) in pins {
            if pin != rust_version {
                violations.push(format!(
                    "{wf_path}:{line}: `RUST_TOOLCHAIN` (`{pin}`) does not match Cargo.toml `rust-version` (`{rust_version}`)"
                ));
            }
        }
    }
    violations
}

// ---------------------------------------------------------------------------
// Repository policy test
// ---------------------------------------------------------------------------

#[test]
fn policy_rust_toolchain_matches_cargo_rust_version() {
    let root = repo_root();
    let cargo_toml = read_repo_file(&root, "Cargo.toml");
    let ci_yml = read_repo_file(&root, ".github/workflows/ci.yml");
    let release_yml = read_repo_file(&root, ".github/workflows/release.yml");
    assert_no_violations(
        "Cargo.toml rust-version == CI/Release RUST_TOOLCHAIN",
        &check_toolchain_version_pinning(
            &cargo_toml,
            &[
                (".github/workflows/ci.yml", &ci_yml),
                (".github/workflows/release.yml", &release_yml),
            ],
        ),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_rust_toolchain_pinning() {
    let cargo_toml = r#"
[package]
name = "tasks"
rust-version = "1.100.1" # MSRV
"#;
    let ci_good = r#"
steps:
  # RUST_TOOLCHAIN: '1.0.0'
  - name: Install Rust toolchain
    env:
      RUST_TOOLCHAIN: '1.100.1' # pinned
    run: |
      echo "RUST_TOOLCHAIN: '0.0.0'"
      rustup toolchain install "$RUST_TOOLCHAIN"
"#;
    let release_good = "    env:\n      RUST_TOOLCHAIN: \"1.100.1\"\n";
    assert!(
        check_toolchain_version_pinning(
            cargo_toml,
            &[("ci.yml", ci_good), ("release.yml", release_good)]
        )
        .is_empty()
    );

    let ci_mismatch = "env:\n  RUST_TOOLCHAIN: '1.99.0'\n";
    let release_missing = "jobs:\n  build:\n    steps: []\n";
    let violations = check_toolchain_version_pinning(
        cargo_toml,
        &[("ci.yml", ci_mismatch), ("release.yml", release_missing)],
    );
    assert_eq!(violations.len(), 2, "got: {violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("ci.yml:2") && v.contains("1.99.0"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("release.yml:1") && v.contains("missing"))
    );

    let cargo_missing = "[package]\nname = \"tasks\"\n";
    let missing_msrv = check_toolchain_version_pinning(cargo_missing, &[("ci.yml", ci_good)]);
    assert_eq!(missing_msrv.len(), 1);
    assert!(missing_msrv[0].contains("missing `[package] rust-version`"));
}
