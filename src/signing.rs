use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::discovery::{ConfigRecord, expand_config_path, parse_git_bool};
use crate::process::{format_failure, run_captured};
use crate::safe_fs::{create_private_temp_dir, read_bounded_regular_file, write_private_new_file};
use crate::worktrees::ActorSignature;

const MAX_SSH_SIG_BYTES: u64 = 64 << 10;
const TRUST_NAMES: &[&str] = &["undefined", "never", "marginal", "fully", "ultimate"];

#[derive(Debug, Clone)]
pub struct SigningPolicy {
    pub sign: bool,
    pub verify: bool,
    pub format: String,
    pub programs: HashMap<String, String>,
    pub key: String,
    pub has_key: bool,
    pub default_key_command: String,
    pub allowed_signers: String,
    pub revocation: String,
    pub minimum_trust: usize,
}

impl Default for SigningPolicy {
    fn default() -> Self {
        let mut programs = HashMap::new();
        programs.insert("openpgp".into(), "gpg".into());
        programs.insert("x509".into(), "gpgsm".into());
        programs.insert("ssh".into(), "ssh-keygen".into());
        Self {
            sign: false,
            verify: false,
            format: "openpgp".into(),
            programs,
            key: String::new(),
            has_key: false,
            default_key_command: String::new(),
            allowed_signers: String::new(),
            revocation: String::new(),
            minimum_trust: 2,
        }
    }
}

fn parse_trust(value: &str) -> Result<usize, String> {
    for (i, &name) in TRUST_NAMES.iter().enumerate() {
        if value.eq_ignore_ascii_case(name) {
            return Ok(i);
        }
    }
    Err(format!("invalid signature trust level {value:?}"))
}

pub fn parse_signing_policy(
    records: &[ConfigRecord],
    home: Option<&Path>,
) -> Result<SigningPolicy, String> {
    let mut p = SigningPolicy::default();
    for rec in records {
        if rec.key == "commit.gpgsign" || rec.key == "merge.verifysignatures" {
            let b =
                parse_git_bool(rec.value.as_deref()).map_err(|e| format!("{}: {e}", rec.key))?;
            if rec.key == "commit.gpgsign" {
                p.sign = b;
            } else {
                p.verify = b;
            }
        }
    }
    if !p.sign && !p.verify {
        return Ok(p);
    }
    let mut legacy_gpg_program: Option<String> = None;
    let mut has_openpgp_program = false;
    for rec in records {
        let key = rec.key.as_str();
        if !matches!(
            key,
            "user.signingkey"
                | "gpg.format"
                | "gpg.mintrustlevel"
                | "gpg.ssh.defaultkeycommand"
                | "gpg.ssh.allowedsignersfile"
                | "gpg.ssh.revocationfile"
                | "gpg.program"
                | "gpg.openpgp.program"
                | "gpg.x509.program"
                | "gpg.ssh.program"
        ) {
            continue;
        }
        let val = rec
            .value
            .as_deref()
            .ok_or_else(|| format!("{key} requires a value"))?;
        match key {
            "user.signingkey" => {
                p.key = val.to_owned();
                p.has_key = true;
            }
            "gpg.format" => {
                if !p.programs.contains_key(val) {
                    return Err(format!("invalid gpg.format {val:?}"));
                }
                p.format = val.to_owned();
            }
            "gpg.mintrustlevel" => p.minimum_trust = parse_trust(val)?,
            "gpg.ssh.defaultkeycommand" => p.default_key_command = val.to_owned(),
            "gpg.ssh.allowedsignersfile" => {
                p.allowed_signers = expand_config_path(val, home)?
                    .to_string_lossy()
                    .into_owned();
            }
            "gpg.ssh.revocationfile" => {
                p.revocation = expand_config_path(val, home)?
                    .to_string_lossy()
                    .into_owned();
            }
            "gpg.program" => {
                legacy_gpg_program = Some(
                    expand_config_path(val, home)?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            "gpg.openpgp.program" => {
                let expanded = expand_config_path(val, home)?
                    .to_string_lossy()
                    .into_owned();
                p.programs.insert("openpgp".to_owned(), expanded);
                has_openpgp_program = true;
            }
            _ => {
                let fmt = key
                    .strip_prefix("gpg.")
                    .and_then(|r| r.strip_suffix(".program"))
                    .unwrap_or("openpgp");
                let expanded = expand_config_path(val, home)?
                    .to_string_lossy()
                    .into_owned();
                p.programs.insert(fmt.to_owned(), expanded);
            }
        }
    }
    if !has_openpgp_program && let Some(program) = legacy_gpg_program {
        p.programs.insert("openpgp".to_owned(), program);
    }
    Ok(p)
}

fn split_git_cmdline(value: &str) -> Result<Vec<String>, String> {
    fn push_word(args: &mut Vec<String>, word: &mut Vec<u8>) -> Result<(), String> {
        let raw = std::mem::take(word);
        let decoded = String::from_utf8(raw)
            .map_err(|_| "defaultKeyCommand produced invalid UTF-8 argument".to_string())?;
        args.push(decoded);
        Ok(())
    }

    let mut args = Vec::new();
    let mut word: Vec<u8> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut in_word = false;
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if quote.is_none() && matches!(c, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c) {
            if in_word {
                push_word(&mut args, &mut word)?;
                in_word = false;
            }
            while i + 1 < bytes.len()
                && matches!(bytes[i + 1], b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
            {
                i += 1;
            }
        } else if quote.is_none() && (c == b'\'' || c == b'"') {
            quote = Some(c);
            in_word = true;
        } else if quote == Some(c) {
            quote = None;
        } else {
            let mut ch = c;
            if ch == b'\\' && quote != Some(b'\'') {
                i += 1;
                if i == bytes.len() {
                    return Err("defaultKeyCommand ends with backslash".to_string());
                }
                ch = bytes[i];
            }
            word.push(ch);
            in_word = true;
        }
        i += 1;
    }
    if quote.is_some() {
        return Err("defaultKeyCommand has unclosed quote".to_string());
    }
    if in_word {
        push_word(&mut args, &mut word)?;
    }
    if args.first().is_none_or(String::is_empty) {
        return Err("defaultKeyCommand has empty executable".to_string());
    }
    Ok(args)
}

fn literal_ssh_key(key: &str) -> (&str, bool) {
    if let Some(rest) = key.strip_prefix("key::") {
        (rest, true)
    } else {
        (key, key.starts_with("ssh-"))
    }
}

pub fn sign_payload(
    policy: &SigningPolicy,
    payload: &[u8],
    committer: &ActorSignature,
    dir: &Path,
    home: Option<&Path>,
) -> Result<Vec<u8>, String> {
    let mut key = policy.key.clone();
    if !policy.has_key {
        if policy.format == "ssh" {
            if policy.default_key_command.is_empty() {
                return Err(
                    "either user.signingKey or gpg.ssh.defaultKeyCommand is required".to_string(),
                );
            }
            let args = split_git_cmdline(&policy.default_key_command)?;
            let res = run_captured(&args, Some(dir), None, None, true);
            if res.code != 0 || res.err.is_some() {
                return Err(format_failure(&args, &res));
            }
            let out = String::from_utf8_lossy(&res.stdout);
            key = out.split('\n').next().unwrap_or("").to_owned();
            if !literal_ssh_key(&key).1 {
                return Err("gpg.ssh.defaultKeyCommand returned no public key".to_string());
            }
        } else {
            key = format!("{} <{}>", committer.name, committer.email);
        }
    }

    let program = policy
        .programs
        .get(&policy.format)
        .cloned()
        .unwrap_or_else(|| "gpg".to_string());

    let output = if policy.format == "ssh" {
        if key.is_empty() {
            return Err("user.signingKey needs to be set for ssh signing".to_string());
        }
        let tmp_dir = make_temp_sig_dir()?;
        let res = (|| -> Result<String, String> {
            let (lit, is_lit) = literal_ssh_key(&key);
            let key_path = if is_lit {
                let p = tmp_dir.join("key");
                write_private_new_file(&p, lit.as_bytes()).map_err(|e| e.to_string())?;
                p
            } else {
                expand_config_path(&key, home)?
            };
            let payload_path = tmp_dir.join("payload");
            write_private_new_file(&payload_path, payload).map_err(|e| e.to_string())?;
            let mut args = vec![
                program,
                "-Y".into(),
                "sign".into(),
                "-n".into(),
                "git".into(),
                "-f".into(),
                key_path.to_string_lossy().into_owned(),
            ];
            if is_lit {
                args.push("-U".into());
            }
            args.push("--".into());
            args.push(payload_path.to_string_lossy().into_owned());
            let run = run_captured(&args, Some(dir), None, None, true);
            if run.code != 0 || run.err.is_some() {
                return Err(format_failure(&args, &run));
            }
            let sig_path = tmp_dir.join("payload.sig");
            let (sig_bytes, _) = read_bounded_regular_file(&sig_path, true, MAX_SSH_SIG_BYTES)
                .map_err(|e| format!("read ssh signature: {e}"))?;
            String::from_utf8(sig_bytes).map_err(|_| "non-UTF-8 ssh signature".to_string())
        })();
        let _ = fs::remove_dir_all(&tmp_dir);
        res?
    } else {
        let args = vec![program, "--status-fd=2".into(), "-bsau".into(), key];
        let run = run_captured(&args, Some(dir), None, Some(payload), true);
        if run.code != 0 || run.err.is_some() {
            return Err(format_failure(&args, &run));
        }
        let diag = String::from_utf8_lossy(&run.stderr);
        if !diag.lines().any(|l| l.starts_with("[GNUPG:] SIG_CREATED ")) {
            return Err(format!("signer did not report SIG_CREATED: {diag}"));
        }
        String::from_utf8(run.stdout).map_err(|_| "non-UTF-8 gpg signature".to_string())?
    };

    let normalized = output.replace("\r\n", "\n");
    validate_armor(&normalized, &policy.format)?;
    Ok(normalized.into_bytes())
}

/// Strict merge signature verification matching `internal/adapters/signing`:
/// - For OpenPGP/X.509: requires exact single `GOODSIG`, exact single `VALIDSIG`,
///   no duplicate `TRUST_*`, and trust >= `policy.minimum_trust` (rejects expired/revoked).
/// - For SSH: runs `ssh-keygen -Y find-principals` then `-Y verify`, honoring
///   `allowedSignersFile`, `revocationFile` (warning if missing), and commit timestamp
///   (skipping `-Overify-time` when timestamp == 0).
pub fn verify_merge_signature(
    policy: &SigningPolicy,
    payload: &[u8],
    signature: &[u8],
    dir: &Path,
    diag_out: Option<&mut dyn std::io::Write>,
) -> Result<(), String> {
    let sig_str =
        std::str::from_utf8(signature).map_err(|_| "commit has non-UTF-8 signature".to_string())?;
    let format = signature_format(sig_str)
        .ok_or_else(|| "commit has no recognized signature".to_string())?;
    let tmp_dir = make_temp_sig_dir()?;
    let res = (|| -> Result<(), String> {
        let sig_path = tmp_dir.join("signature");
        write_private_new_file(&sig_path, signature).map_err(|e| e.to_string())?;
        if format == "ssh" {
            return verify_ssh_signature(policy, payload, &sig_path, dir, diag_out);
        }
        let program = policy
            .programs
            .get(format)
            .cloned()
            .unwrap_or_else(|| "gpg".to_string());
        let mut args = vec![program];
        if format == "openpgp" {
            args.push("--keyid-format=long".into());
        }
        args.extend([
            "--status-fd=1".into(),
            "--verify".into(),
            "--".into(),
            sig_path.to_string_lossy().into_owned(),
            "-".into(),
        ]);
        let run = run_captured(&args, Some(dir), None, Some(payload), true);
        if run.code != 0 || run.err.is_some() {
            return Err(format_failure(&args, &run));
        }
        let output = String::from_utf8_lossy(&run.stdout);
        let mut good = false;
        let mut exclusive = 0usize;
        let mut valid = 0usize;
        let mut trusts = 0usize;
        let mut level = 0usize;

        for line in output.lines() {
            let Some(status) = line.strip_prefix("[GNUPG:] ") else {
                continue;
            };
            for tag in [
                "GOODSIG ",
                "BADSIG ",
                "ERRSIG ",
                "EXPSIG ",
                "EXPKEYSIG ",
                "REVKEYSIG ",
            ] {
                if status.starts_with(tag) {
                    exclusive += 1;
                    good = tag == "GOODSIG ";
                }
            }
            if status.starts_with("VALIDSIG ") {
                valid += 1;
            }
            if let Some(rest) = status.strip_prefix("TRUST_") {
                trusts += 1;
                if trusts > 1 {
                    return Err("commit has duplicate signature trust status".to_string());
                }
                let word = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| "invalid signer trust status".to_string())?;
                level = parse_trust(word)?;
            }
        }
        if !good || exclusive != 1 || valid != 1 {
            return Err(
                "commit has a bad, absent, expired, revoked or ambiguous signature".to_string(),
            );
        }
        if level < policy.minimum_trust {
            return Err(format!(
                "commit signature trust {} is below {}",
                TRUST_NAMES[level], TRUST_NAMES[policy.minimum_trust]
            ));
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

fn commit_verify_time_arg(payload: &[u8]) -> Result<Option<String>, String> {
    let header = payload
        .windows(2)
        .position(|w| w == b"\n\n")
        .map_or(payload, |i| &payload[..i]);
    for raw_line in header.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if !line.starts_with(b"committer ") {
            continue;
        }
        let Some(end) = line.windows(2).rposition(|w| w == b"> ") else {
            break;
        };
        let tail = std::str::from_utf8(&line[end + 2..])
            .map_err(|_| "signed commit has invalid committer timestamp".to_string())?;
        let fields: Vec<&str> = tail.split_whitespace().collect();
        if fields.len() != 2 {
            break;
        }
        let ts: i64 = fields[0]
            .parse()
            .map_err(|_| "signed commit has invalid committer timestamp".to_string())?;
        if ts == 0 {
            return Ok(None);
        }
        let date = crate::query::format_utc_date(ts).replace('-', "");
        let rem = ts.rem_euclid(86_400);
        let h = rem / 3600;
        let m = (rem % 3600) / 60;
        let s = rem % 60;
        return Ok(Some(format!("-Overify-time={date}{h:02}{m:02}{s:02}Z")));
    }
    Err("signed commit has invalid committer timestamp".to_string())
}

fn verify_ssh_signature(
    policy: &SigningPolicy,
    payload: &[u8],
    sig_path: &Path,
    dir: &Path,
    diag_out: Option<&mut dyn std::io::Write>,
) -> Result<(), String> {
    if policy.allowed_signers.is_empty() {
        return Err(
            "gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification"
                .to_string(),
        );
    }
    let when = commit_verify_time_arg(payload)?;
    let program = policy
        .programs
        .get("ssh")
        .cloned()
        .unwrap_or_else(|| "ssh-keygen".to_string());
    let mut find_args = vec![
        program.clone(),
        "-Y".into(),
        "find-principals".into(),
        "-f".into(),
        policy.allowed_signers.clone(),
        "-s".into(),
        sig_path.to_string_lossy().into_owned(),
    ];
    if let Some(ref w) = when {
        find_args.push(w.clone());
    }
    let find_run = run_captured(&find_args, Some(dir), None, None, true);
    let principals_str = String::from_utf8_lossy(&find_run.stdout);
    if find_run.code != 0 || find_run.err.is_some() || principals_str.trim().is_empty() {
        return Err("SSH signature has no allowed principal".to_string());
    }

    let mut revocation = policy.revocation.clone();
    if !revocation.is_empty() {
        let rev_path = if Path::new(&revocation).is_absolute() {
            PathBuf::from(&revocation)
        } else {
            dir.join(&revocation)
        };
        if let Err(err) = fs::metadata(&rev_path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(format!(
                    "stat ssh signing revocation file {}: {err}",
                    rev_path.display()
                ));
            }
            if let Some(w) = diag_out {
                let _ = writeln!(
                    w,
                    "warning: ssh signing revocation file configured but not found: {}",
                    crate::terminal::plain(&revocation)
                );
            }
            revocation.clear();
        }
    }

    let mut last_err = "SSH signature verification failed".to_string();
    for raw_principal in principals_str.lines() {
        let principal = raw_principal.trim_end_matches('\r');
        if principal.is_empty() {
            continue;
        }
        let mut verify_args = vec![
            program.clone(),
            "-Y".into(),
            "verify".into(),
            "-n".into(),
            "git".into(),
            "-f".into(),
            policy.allowed_signers.clone(),
            "-I".into(),
            principal.to_owned(),
            "-s".into(),
            sig_path.to_string_lossy().into_owned(),
        ];
        if let Some(ref w) = when {
            verify_args.push(w.clone());
        }
        if !revocation.is_empty() {
            verify_args.push("-r".into());
            verify_args.push(revocation.clone());
        }
        let run = run_captured(&verify_args, Some(dir), None, Some(payload), true);
        if run.code != 0 || run.err.is_some() {
            last_err = format_failure(&verify_args, &run);
            continue;
        }
        let out = String::from_utf8_lossy(&run.stdout);
        let first_line = out.lines().next().unwrap_or("");
        let prefix = "Good \"git\" signature for ";
        let valid_fmt = first_line.starts_with(prefix)
            && first_line
                .rfind(" with ")
                .is_some_and(|i| i >= prefix.len() && first_line[i..].contains("key "));
        if !valid_fmt {
            last_err = "malformed SSH verification output".to_string();
            continue;
        }
        if policy.minimum_trust > 3 {
            return Err("SSH signature trust fully is below ultimate".to_string());
        }
        return Ok(());
    }
    Err(last_err)
}

pub fn signature_format(sig: &str) -> Option<&'static str> {
    if sig.starts_with("-----BEGIN PGP SIGNATURE-----")
        || sig.starts_with("-----BEGIN PGP MESSAGE-----")
    {
        Some("openpgp")
    } else if sig.starts_with("-----BEGIN SIGNED MESSAGE-----") {
        Some("x509")
    } else if sig.starts_with("-----BEGIN SSH SIGNATURE-----") {
        Some("ssh")
    } else {
        None
    }
}

pub fn validate_armor(sig: &str, expected_format: &str) -> Result<(), String> {
    if sig.contains('\0') || signature_format(sig) != Some(expected_format) {
        return Err("signer returned an empty or incompatible signature".to_string());
    }
    let lines: Vec<&str> = sig.trim_end_matches('\n').split('\n').collect();
    if lines.len() < 3 || lines[lines.len() - 1] != lines[0].replacen("BEGIN", "END", 1) {
        return Err("signer returned malformed signature armor".to_string());
    }
    let body = &lines[1..lines.len() - 1];
    let last_non_empty = body.iter().rposition(|line| !line.is_empty());
    let mut b64 = String::new();
    for (idx, &line) in body.iter().enumerate() {
        if line.is_empty() || line.contains(':') {
            continue;
        }
        if expected_format == "openpgp"
            && Some(idx) == last_non_empty
            && is_openpgp_crc24_line(line)
        {
            continue;
        }
        b64.push_str(line);
    }
    if b64.is_empty() || !is_valid_base64(&b64) {
        return Err("signer returned malformed signature data".to_string());
    }
    Ok(())
}

fn is_openpgp_crc24_line(line: &str) -> bool {
    line.strip_prefix('=')
        .is_some_and(|rest| rest.len() == 4 && !rest.contains('=') && is_valid_base64(rest))
}

fn is_valid_base64(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return false;
    }
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 {
        return false;
    }
    bytes[..bytes.len() - pad]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}

fn make_temp_sig_dir() -> Result<PathBuf, String> {
    create_private_temp_dir(&std::env::temp_dir(), "task-signature-")
        .map_err(|e| format!("create signature tempdir: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn commit_verify_time_arg_formats_utc_with_z_suffix() {
        let payload = b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> 1717245000 -0700\n\nmsg\n";
        // 1717245000 == 2024-06-01T12:30:00Z
        assert_eq!(
            commit_verify_time_arg(payload).unwrap(),
            Some("-Overify-time=20240601123000Z".to_string())
        );

        let epoch0 = b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> 0 +0000\n\nmsg\n";
        assert_eq!(commit_verify_time_arg(epoch0).unwrap(), None);
    }

    #[test]
    fn commit_verify_time_arg_handles_non_utf8_payload_and_rejects_malformed_timestamps() {
        // Non-UTF-8 bytes in author header, committer name, and commit message body
        // (e.g. ISO-8859-1 / legacy encoding) must not break timestamp parsing.
        let payload = b"tree 0000000000000000000000000000000000000000\n\
author Jos\xe9 <jose@example.invalid> 1717245000 -0700\n\
committer Ren\xe9 <rene@example.invalid> 1717245000 -0700\n\
encoding ISO-8859-1\n\
\n\
caf\xe9 \xff\n";
        assert_eq!(
            commit_verify_time_arg(payload).unwrap(),
            Some("-Overify-time=20240601123000Z".to_string())
        );

        let epoch0_non_utf8 = b"tree 0000000000000000000000000000000000000000\n\
author Jos\xe9 <jose@example.invalid> 0 +0000\n\
committer Ren\xe9 <rene@example.invalid> 0 +0000\n\
\n\
\xfe\xff\n";
        assert_eq!(commit_verify_time_arg(epoch0_non_utf8).unwrap(), None);

        // Malformed committer headers and timestamps must still be rejected.
        let malformed: &[&[u8]] = &[
            // Missing committer header altogether.
            b"tree 0000000000000000000000000000000000000000\n\
author Jos\xe9 <jose@example.invalid> 1717245000 -0700\n\nmsg\n",
            // Committer line only in message body (after \n\n), not in headers.
            b"tree 0000000000000000000000000000000000000000\n\
author Jos\xe9 <jose@example.invalid> 1717245000 -0700\n\n\
committer Alice <alice@example.invalid> 1717245000 -0700\n",
            // Missing "> " separator.
            b"tree 0000000000000000000000000000000000000000\n\
committer Alice 1717245000 -0700\n\nmsg\n",
            // Missing timezone offset.
            b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> 1717245000\n\nmsg\n",
            // Extra trailing field.
            b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> 1717245000 -0700 extra\n\nmsg\n",
            // Non-numeric timestamp.
            b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> not-a-ts -0700\n\nmsg\n",
            // Non-UTF-8 bytes in timestamp/offset tail.
            b"tree 0000000000000000000000000000000000000000\n\
committer Alice <alice@example.invalid> 1717245000 \xff000\n\nmsg\n",
        ];
        for bad in malformed {
            assert_eq!(
                commit_verify_time_arg(bad).unwrap_err(),
                "signed commit has invalid committer timestamp",
                "expected invalid committer timestamp for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn split_git_cmdline_preserves_multibyte_utf8() {
        let args =
            split_git_cmdline("/Users/josé/bin/key-cmd --label \"日本語 café\" 'π/2' \\é").unwrap();
        assert_eq!(
            args,
            vec![
                "/Users/josé/bin/key-cmd",
                "--label",
                "日本語 café",
                "π/2",
                "é",
            ]
        );
    }

    #[test]
    fn split_git_cmdline_handles_leading_trailing_and_consecutive_whitespace() {
        assert_eq!(
            split_git_cmdline(" ssh-add -L").unwrap(),
            vec!["ssh-add", "-L"]
        );
        assert_eq!(
            split_git_cmdline("ssh-add -L ").unwrap(),
            vec!["ssh-add", "-L"]
        );
        assert_eq!(
            split_git_cmdline(" \t\n\r\x0b\x0c ssh-add   \t\n -L  \t ").unwrap(),
            vec!["ssh-add", "-L"]
        );
    }

    #[test]
    fn split_git_cmdline_preserves_quoted_empty_args_and_rejects_empty_executable() {
        assert_eq!(
            split_git_cmdline("ssh-add \"\" '' -L \"\"").unwrap(),
            vec!["ssh-add", "", "", "-L", ""]
        );
        assert_eq!(
            split_git_cmdline("  ssh-add \"\"  ").unwrap(),
            vec!["ssh-add", ""]
        );
        assert_eq!(
            split_git_cmdline("").unwrap_err(),
            "defaultKeyCommand has empty executable"
        );
        assert_eq!(
            split_git_cmdline("   \t\n ").unwrap_err(),
            "defaultKeyCommand has empty executable"
        );
        assert_eq!(
            split_git_cmdline("\"\" -L").unwrap_err(),
            "defaultKeyCommand has empty executable"
        );
        assert_eq!(
            split_git_cmdline("  '' -L").unwrap_err(),
            "defaultKeyCommand has empty executable"
        );
    }

    #[test]
    fn parse_signing_policy_openpgp_program_takes_precedence_over_gpg_program() {
        use crate::discovery::ConfigScope;

        let rec = |key: &str, value: &str| ConfigRecord {
            key: key.to_string(),
            value: Some(value.to_string()),
            origin: None,
            scope: ConfigScope::Local,
        };

        // gpg.program before gpg.openpgp.program
        let p = parse_signing_policy(
            &[
                rec("commit.gpgsign", "true"),
                rec("gpg.program", "/legacy/gpg"),
                rec("gpg.openpgp.program", "/explicit/gpg"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(p.programs["openpgp"], "/explicit/gpg");

        // gpg.openpgp.program before gpg.program (later gpg.program must not clobber)
        let p = parse_signing_policy(
            &[
                rec("commit.gpgsign", "true"),
                rec("gpg.openpgp.program", "/explicit/gpg"),
                rec("gpg.program", "/legacy/gpg"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(p.programs["openpgp"], "/explicit/gpg");

        // Only gpg.program falls back to openpgp (last value wins)
        let p = parse_signing_policy(
            &[
                rec("commit.gpgsign", "true"),
                rec("gpg.program", "/legacy/gpg1"),
                rec("gpg.program", "/legacy/gpg2"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(p.programs["openpgp"], "/legacy/gpg2");

        // Neither set preserves default
        let p = parse_signing_policy(&[rec("commit.gpgsign", "true")], None).unwrap();
        assert_eq!(p.programs["openpgp"], "gpg");
    }

    #[test]
    fn validate_armor_accepts_valid_pgp_ssh_and_x509_armor() {
        let pgp_sig = "\
-----BEGIN PGP SIGNATURE-----
Version: GnuPG v2

QUJDRA==
=abcd
-----END PGP SIGNATURE-----
";
        validate_armor(pgp_sig, "openpgp").unwrap();

        let pgp_msg = "\
-----BEGIN PGP MESSAGE-----

QUJDREVGR0g=
-----END PGP MESSAGE-----";
        validate_armor(pgp_msg, "openpgp").unwrap();

        let ssh_sig = "\
-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAA=
-----END SSH SIGNATURE-----
";
        validate_armor(ssh_sig, "ssh").unwrap();

        let x509_sig = "\
-----BEGIN SIGNED MESSAGE-----
QUJDRA==
-----END SIGNED MESSAGE-----
";
        validate_armor(x509_sig, "x509").unwrap();
    }

    #[test]
    fn validate_armor_rejects_mismatched_and_malformed_armor() {
        let pgp_sig = "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n";
        let ssh_sig = "-----BEGIN SSH SIGNATURE-----\nQUJDRA==\n-----END SSH SIGNATURE-----\n";

        // Format mismatch, non-armor, empty, and embedded NUL.
        for (sig, format) in [
            (pgp_sig, "ssh"),
            (ssh_sig, "openpgp"),
            ("not armor", "openpgp"),
            ("", "openpgp"),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJD\0RA==\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
        ] {
            assert_eq!(
                validate_armor(sig, format).unwrap_err(),
                "signer returned an empty or incompatible signature",
                "expected incompatible error for {sig:?} as {format:?}"
            );
        }

        // Malformed armor framing (too few lines, missing/mismatched END line).
        for (sig, format) in [
            (
                "-----BEGIN PGP SIGNATURE-----\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\nQUJDRA==\n-----END SSH SIGNATURE-----\n",
                "openpgp",
            ),
            ("-----BEGIN SSH SIGNATURE-----\nQUJDRA==\n", "ssh"),
        ] {
            assert_eq!(
                validate_armor(sig, format).unwrap_err(),
                "signer returned malformed signature armor",
                "expected malformed armor error for {sig:?}"
            );
        }

        // Malformed base64 payload (empty body, bad length, bad padding, invalid chars).
        for (sig, format) in [
            (
                "-----BEGIN PGP SIGNATURE-----\nVersion: GnuPG\n\n=abcd\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nABC\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\nA===\n-----END SSH SIGNATURE-----\n",
                "ssh",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\nAB=C\n-----END SSH SIGNATURE-----\n",
                "ssh",
            ),
            (
                "-----BEGIN SSH SIGNATURE-----\n!@#$\n-----END SSH SIGNATURE-----\n",
                "ssh",
            ),
        ] {
            assert_eq!(
                validate_armor(sig, format).unwrap_err(),
                "signer returned malformed signature data",
                "expected malformed data error for {sig:?}"
            );
        }
    }

    #[test]
    fn validate_armor_accepts_70_column_wrapped_ssh_signature_ending_with_padding_line() {
        // 52 raw bytes encode to 70 base64 data chars followed by "==".
        // At OpenSSH's 70-column wrap width, "==" lands on its own line.
        let line70 = "U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(line70.len(), 70);

        let ssh_52 =
            format!("-----BEGIN SSH SIGNATURE-----\n{line70}\n==\n-----END SSH SIGNATURE-----\n");
        validate_armor(&ssh_52, "ssh").unwrap();

        // 157 raw bytes (105 + 52) encode to 3 * 70 base64 data chars followed by "==".
        let ssh_157 = format!(
            "-----BEGIN SSH SIGNATURE-----\n{line70}\n{line70}\n{line70}\n==\n-----END SSH SIGNATURE-----\n"
        );
        validate_armor(&ssh_157, "ssh").unwrap();

        // X.509 and OpenPGP payloads ending with a standalone "==" padding line are also preserved.
        let x509_52 =
            format!("-----BEGIN SIGNED MESSAGE-----\n{line70}\n==\n-----END SIGNED MESSAGE-----\n");
        validate_armor(&x509_52, "x509").unwrap();

        let pgp_52 =
            format!("-----BEGIN PGP SIGNATURE-----\n\n{line70}\n==\n-----END PGP SIGNATURE-----\n");
        validate_armor(&pgp_52, "openpgp").unwrap();
    }

    #[test]
    fn validate_armor_restricts_crc24_checksum_skipping_to_valid_final_openpgp_line() {
        // Valid OpenPGP CRC-24 lines (including '+'/'/', trailing blank line, PGP MESSAGE).
        for sig in [
            "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=A9+/\n-----END PGP SIGNATURE-----\n",
            "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=abcd\n\n-----END PGP SIGNATURE-----\n",
            "-----BEGIN PGP MESSAGE-----\n\nQUJDREVGR0g=\n=0123\n-----END PGP MESSAGE-----\n",
        ] {
            validate_armor(sig, "openpgp")
                .unwrap_or_else(|e| panic!("expected valid openpgp armor for {sig:?}, got: {e}"));
        }

        // Invalid or misplaced CRC-24 lines in OpenPGP, and CRC-24-like lines in SSH / X.509.
        let rejected = [
            // CRC-24 not in final non-empty position.
            (
                "-----BEGIN PGP SIGNATURE-----\n\n=abcd\nQUJDRA==\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJD\n=abcd\nRA==\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=abcd\n=efgh\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            // Wrong length CRC-24 lines.
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=abc\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=abcde\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n==\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            // Padding or '=' inside the 4-char CRC-24 value.
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=ab==\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=abc=\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=a=bc\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n==abc\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            // Non-base64 characters (ASCII and multi-byte UTF-8 with 5-byte total length).
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=ab!c\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            (
                "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n=ébc\n-----END PGP SIGNATURE-----\n",
                "openpgp",
            ),
            // Never skip '='-prefixed lines in SSH or X.509.
            (
                "-----BEGIN SSH SIGNATURE-----\nQUJDRA==\n=abcd\n-----END SSH SIGNATURE-----\n",
                "ssh",
            ),
            (
                "-----BEGIN SIGNED MESSAGE-----\nQUJDRA==\n=abcd\n-----END SIGNED MESSAGE-----\n",
                "x509",
            ),
        ];

        for (sig, format) in rejected {
            assert_eq!(
                validate_armor(sig, format).unwrap_err(),
                "signer returned malformed signature data",
                "expected malformed data error for {sig:?} as {format:?}"
            );
        }
    }

    #[test]
    fn make_temp_sig_dir_creates_0700_unique_dirs() {
        let d1 = make_temp_sig_dir().unwrap();
        let d2 = make_temp_sig_dir().unwrap();
        assert_ne!(d1, d2);
        let m1 = fs::symlink_metadata(&d1).unwrap().permissions().mode() & 0o777;
        let m2 = fs::symlink_metadata(&d2).unwrap().permissions().mode() & 0o777;
        assert_eq!(m1, 0o700);
        assert_eq!(m2, 0o700);
        let _ = fs::remove_dir_all(&d1);
        let _ = fs::remove_dir_all(&d2);
    }

    #[test]
    fn verify_merge_signature_gpg_trust_and_status_policies() {
        use crate::discovery::ConfigScope;

        let tmp = tempfile::TempDir::new().unwrap();
        let fake_gpg = tmp.path().join("fake-gpg.sh");
        let make_gpg = |body: &str| {
            crate::test_common::write_executable(
                &fake_gpg,
                &format!("#!/bin/sh\ncat >/dev/null\n{body}\n"),
            );
        };

        let sig = b"-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n";
        let payload = b"tree 0000000000000000000000000000000000000000\ncommitter Test <t@e> 1700000000 +0000\n\nmsg\n";

        let records = vec![
            ConfigRecord {
                key: "merge.verifysignatures".into(),
                value: Some("true".into()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.program".into(),
                value: Some(fake_gpg.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.mintrustlevel".into(),
                value: Some("fully".into()),
                origin: None,
                scope: ConfigScope::Local,
            },
        ];
        let policy = parse_signing_policy(&records, Some(tmp.path())).unwrap();
        assert!(policy.verify && policy.minimum_trust == 3);

        // 1. GOODSIG + VALIDSIG + TRUST_ULTIMATE -> OK.
        make_gpg(
            "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n'",
        );
        verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap();

        // 2. TRUST_MARGINAL below `fully` -> rejected.
        make_gpg(
            "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_MARGINAL 0 pgp\\n'",
        );
        let err = verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap_err();
        assert!(err.contains("below fully"), "got: {err}");

        // 3. Duplicate TRUST line -> rejected.
        make_gpg(
            "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n[GNUPG:] TRUST_NEVER 0 pgp\\n'",
        );
        let err = verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap_err();
        assert!(err.contains("duplicate"), "got: {err}");

        // 4. EXPSIG -> rejected.
        make_gpg(
            "printf '[GNUPG:] EXPSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n'",
        );
        assert!(verify_merge_signature(&policy, payload, sig, tmp.path(), None).is_err());
    }

    #[test]
    fn verify_merge_signature_ssh_missing_revocation_warning_and_epoch0() {
        use crate::discovery::ConfigScope;

        let tmp = tempfile::TempDir::new().unwrap();
        let fake_ssh = tmp.path().join("fake-ssh-keygen.sh");
        crate::test_common::write_executable(
            &fake_ssh,
            "#!/bin/sh\nif [ \"$2\" = \"find-principals\" ]; then echo 'alice@example.invalid'; exit 0; fi\ncat >/dev/null\necho 'Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc'\n",
        );

        let allowed = tmp.path().join("allowed_signers");
        fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
        let ssh_records = vec![
            ConfigRecord {
                key: "merge.verifysignatures".into(),
                value: Some("true".into()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.ssh.program".into(),
                value: Some(fake_ssh.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.ssh.allowedsignersfile".into(),
                value: Some(allowed.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.ssh.revocationfile".into(),
                value: Some(
                    tmp.path()
                        .join("missing-revocations")
                        .to_string_lossy()
                        .into_owned(),
                ),
                origin: None,
                scope: ConfigScope::Local,
            },
        ];
        let ssh_policy = parse_signing_policy(&ssh_records, Some(tmp.path())).unwrap();
        let ssh_sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        let epoch0_payload =
            b"tree 0000000000000000000000000000000000000000\ncommitter Test <t@e> 0 +0000\n\nmsg\n";
        let mut diag = Vec::new();
        verify_merge_signature(
            &ssh_policy,
            epoch0_payload,
            ssh_sig,
            tmp.path(),
            Some(&mut diag),
        )
        .unwrap();
        assert!(
            String::from_utf8_lossy(&diag).contains("revocation file configured but not found")
        );
    }
}
