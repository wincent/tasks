use crate::lexer::{
    Token, TokenKind, as_file_refs, assert_no_violations, collapse_ws, collect_rs_files,
    find_matching_delim, find_matching_open_delim, find_top_level_punct, load_repo_files,
    repo_root, scan_until_semicolon, split_top_level_commas, tokenize, unwrap_outer_parens,
};

// ---------------------------------------------------------------------------
// ADR-0014 FFI syntax hazards: `.d_name` references & variadic FFI calls
// ---------------------------------------------------------------------------

fn is_rust_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "raw"
            | "ref"
            | "return"
            | "static"
            | "struct"
            | "trait"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "yield"
    )
}

fn find_d_name_place_start(tokens: &[Token], src: &str, dot_idx: usize) -> usize {
    let mut cur = dot_idx;
    loop {
        if cur == 0 {
            break;
        }
        let prev = tokens[cur - 1];
        if prev.is_punct(')') || prev.is_punct(']') {
            let Some(open) = find_matching_open_delim(tokens, cur - 1) else {
                break;
            };
            cur = open;
            if cur > 0 {
                let before = tokens[cur - 1];
                let is_postfix_head = (before.kind == TokenKind::Ident
                    && !is_rust_keyword(before.text(src)))
                    || before.is_punct(')')
                    || before.is_punct(']')
                    || before.is_punct('*')
                    || before.is_punct('.');
                if is_postfix_head {
                    continue;
                }
            }
            break;
        } else if prev.kind == TokenKind::Ident && !is_rust_keyword(prev.text(src)) {
            cur -= 1;
            if cur > 0 && tokens[cur - 1].is_punct('.') {
                cur -= 1;
                continue;
            }
            if cur >= 2 && tokens[cur - 1].is_punct(':') && tokens[cur - 2].is_punct(':') {
                cur -= 2;
                continue;
            }
            if cur > 0 && tokens[cur - 1].is_punct('*') {
                continue;
            }
            break;
        } else if prev.is_punct('*') {
            cur -= 1;
            continue;
        } else {
            break;
        }
    }
    while cur > 0 && tokens[cur - 1].is_punct('(') {
        if find_matching_delim(tokens, cur - 1).is_some_and(|close| close > dot_idx + 1) {
            cur -= 1;
        } else {
            break;
        }
    }
    cur
}

fn is_non_raw_ref_to_d_name(tokens: &[Token], src: &str, dot_idx: usize) -> bool {
    let place_start = find_d_name_place_start(tokens, src, dot_idx);
    if place_start >= 3
        && tokens[place_start - 3].is_punct('&')
        && tokens[place_start - 2].is_ident(src, "raw")
        && (tokens[place_start - 1].is_ident(src, "const")
            || tokens[place_start - 1].is_ident(src, "mut"))
    {
        return false;
    }
    if place_start >= 2
        && tokens[place_start - 2].is_punct('&')
        && tokens[place_start - 1].is_ident(src, "mut")
    {
        return true;
    }
    if place_start >= 1 && tokens[place_start - 1].is_punct('&') {
        let mut first_amp = place_start - 1;
        while first_amp > 0 && tokens[first_amp - 1].is_punct('&') {
            first_amp -= 1;
        }
        if first_amp == 0 {
            return true;
        }
        let before = tokens[first_amp - 1];
        let ends_expr = before.kind == TokenKind::Literal
            || before.is_punct(')')
            || before.is_punct(']')
            || (before.kind == TokenKind::Ident && !is_rust_keyword(before.text(src)));
        return !ends_expr;
    }
    false
}

fn check_no_d_name_as_ptr(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        for idx in 0..tokens.len().saturating_sub(1) {
            if !tokens[idx].is_punct('.') || !tokens[idx + 1].is_ident(src, "d_name") {
                continue;
            }
            if tokens.get(idx + 2).is_some_and(|t| t.is_punct('.')) {
                let member = tokens
                    .get(idx + 3)
                    .map(|t| t.text(src))
                    .unwrap_or("<member>");
                violations.push(format!(
                    "{}:{}: forbidden `.d_name.{member}` creates an intermediate reference over `libc::dirent`; use `(&raw const (*entry).d_name).cast::<libc::c_char>()` instead (ADR-0014)",
                    path, tokens[idx + 1].line
                ));
            } else if is_non_raw_ref_to_d_name(&tokens, src, idx) {
                violations.push(format!(
                    "{}:{}: forbidden non-raw reference over `.d_name` creates an intermediate reference over `libc::dirent`; use `&raw const (*entry).d_name` / `&raw mut (*entry).d_name` instead (ADR-0014)",
                    path, tokens[idx + 1].line
                ));
            }
        }
    }
    violations
}

fn is_libc_or_imported_call(tokens: &[Token], ident_idx: usize, src: &str, name: &str) -> bool {
    if !tokens[ident_idx].is_ident(src, name)
        || !tokens.get(ident_idx + 1).is_some_and(|t| t.is_punct('('))
    {
        return false;
    }
    if ident_idx == 0 {
        return true;
    }
    let prev = tokens[ident_idx - 1];
    if prev.is_ident(src, "fn") || prev.is_punct('.') {
        return false;
    }
    if ident_idx >= 2 && tokens[ident_idx - 2].is_punct(':') && prev.is_punct(':') {
        return ident_idx >= 3 && tokens[ident_idx - 3].is_ident(src, "libc");
    }
    true
}

fn check_sys_syscall_variadic_args(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        let mut idx = 0usize;
        while idx + 1 < tokens.len() {
            if is_libc_or_imported_call(&tokens, idx, src, "syscall") {
                if let Some(close) = find_matching_delim(&tokens, idx + 1) {
                    let args = split_top_level_commas(&tokens[idx + 2..close]);
                    for (arg_pos, arg) in args.iter().enumerate().skip(1) {
                        if arg.is_empty() {
                            continue;
                        }
                        if !syscall_arg_is_safe(&tokens, idx, arg, src, 4) {
                            let arg_src = &src[arg[0].start..arg.last().unwrap().end];
                            violations.push(format!(
                                "{}:{}: `syscall` variadic argument #{} (`{}`) must be a pointer expression (e.g. `.as_ptr()`, `.cast()`, `&raw `) or explicitly widened with `as libc::c_long` / `as libc::c_ulong` (ADR-0014)",
                                path,
                                arg[0].line,
                                arg_pos + 1,
                                collapse_ws(arg_src),
                            ));
                        }
                    }
                    idx = close + 1;
                    continue;
                }
            }
            idx += 1;
        }
    }
    violations
}

fn check_openat_variadic_mode_arg(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        let mut idx = 0usize;
        while idx + 1 < tokens.len() {
            if is_libc_or_imported_call(&tokens, idx, src, "openat") {
                if let Some(close) = find_matching_delim(&tokens, idx + 1) {
                    let args: Vec<&[Token]> = split_top_level_commas(&tokens[idx + 2..close])
                        .into_iter()
                        .filter(|arg| !arg.is_empty())
                        .collect();
                    if let Some(&mode_arg) = args.get(3) {
                        if !openat_mode_arg_is_safe(&tokens, idx, mode_arg, src, 4) {
                            let arg_src = &src[mode_arg[0].start..mode_arg.last().unwrap().end];
                            violations.push(format!(
                                "{}:{}: `openat` 4th variadic `mode` argument (`{}`) must be explicitly widened with `as libc::c_uint` or `as libc::c_int` (macOS `mode_t` is `u16`, ADR-0014)",
                                path,
                                mode_arg[0].line,
                                collapse_ws(arg_src),
                            ));
                        }
                    }
                    for (extra_idx, &extra_arg) in args.iter().enumerate().skip(4) {
                        let arg_src = &src[extra_arg[0].start..extra_arg.last().unwrap().end];
                        violations.push(format!(
                            "{}:{}: unexpected `openat` variadic argument #{} (`{}`) beyond `mode` (ADR-0014)",
                            path,
                            extra_arg[0].line,
                            extra_idx + 1,
                            collapse_ws(arg_src),
                        ));
                    }
                    idx = close + 1;
                    continue;
                }
            }
            idx += 1;
        }
    }
    violations
}

fn syscall_arg_is_safe(
    all_tokens: &[Token],
    call_idx: usize,
    arg: &[Token],
    src: &str,
    depth: usize,
) -> bool {
    let arg = unwrap_outer_parens(arg);
    if arg.is_empty() {
        return false;
    }
    if is_widened_libc_cast(arg, src, &["c_long", "c_ulong"]) || is_pointer_expr(arg, src) {
        return true;
    }
    if depth > 0 && arg.len() == 1 && arg[0].kind == TokenKind::Ident {
        let var_name = arg[0].text(src);
        if let Some(binding) = find_local_let_binding(all_tokens, call_idx, var_name, src) {
            if let Some(ty) = binding.ty {
                if is_safe_syscall_type(ty, src) {
                    return true;
                }
            }
            if let Some(init) = binding.init {
                return syscall_arg_is_safe(all_tokens, binding.let_idx, init, src, depth - 1);
            }
        }
    }
    false
}

fn openat_mode_arg_is_safe(
    all_tokens: &[Token],
    call_idx: usize,
    arg: &[Token],
    src: &str,
    depth: usize,
) -> bool {
    let arg = unwrap_outer_parens(arg);
    if arg.is_empty() {
        return false;
    }
    if is_widened_libc_cast(arg, src, &["c_uint", "c_int"]) {
        return true;
    }
    if depth > 0 && arg.len() == 1 && arg[0].kind == TokenKind::Ident {
        let var_name = arg[0].text(src);
        if let Some(binding) = find_local_let_binding(all_tokens, call_idx, var_name, src) {
            if let Some(ty) = binding.ty {
                if is_libc_type(ty, src, &["c_uint", "c_int"]) {
                    return true;
                }
            }
            if let Some(init) = binding.init {
                return openat_mode_arg_is_safe(all_tokens, binding.let_idx, init, src, depth - 1);
            }
        }
    }
    false
}

fn is_widened_libc_cast(arg: &[Token], src: &str, allowed_types: &[&str]) -> bool {
    let len = arg.len();
    len >= 5
        && arg[len - 5].is_ident(src, "as")
        && arg[len - 4].is_ident(src, "libc")
        && arg[len - 3].is_punct(':')
        && arg[len - 2].is_punct(':')
        && allowed_types
            .iter()
            .any(|&ty| arg[len - 1].is_ident(src, ty))
}

fn is_libc_type(ty: &[Token], src: &str, allowed_types: &[&str]) -> bool {
    let ty = unwrap_outer_parens(ty);
    ty.len() == 4
        && ty[0].is_ident(src, "libc")
        && ty[1].is_punct(':')
        && ty[2].is_punct(':')
        && allowed_types.iter().any(|&name| ty[3].is_ident(src, name))
}

fn is_pointer_expr(arg: &[Token], src: &str) -> bool {
    if let Some(as_idx) = find_last_top_level_as(arg, src) {
        return arg.get(as_idx + 1).is_some_and(|t| t.is_punct('*'))
            && arg
                .get(as_idx + 2)
                .is_some_and(|t| t.is_ident(src, "const") || t.is_ident(src, "mut"));
    }
    if arg.len() >= 3
        && arg[0].is_punct('&')
        && arg[1].is_ident(src, "raw")
        && (arg[2].is_ident(src, "const") || arg[2].is_ident(src, "mut"))
    {
        return true;
    }
    if has_trailing_ptr_method(arg, src) {
        return true;
    }
    let len = arg.len();
    len >= 3
        && arg[len - 2].is_punct('(')
        && arg[len - 1].is_punct(')')
        && (arg[len - 3].is_ident(src, "null") || arg[len - 3].is_ident(src, "null_mut"))
}

fn find_last_top_level_as(arg: &[Token], src: &str) -> Option<usize> {
    let mut last = None;
    let mut idx = 0usize;
    while idx < arg.len() {
        if arg[idx].is_punct('(') || arg[idx].is_punct('[') || arg[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(arg, idx) {
                idx = close + 1;
                continue;
            }
        } else if arg[idx].is_ident(src, "as") {
            last = Some(idx);
        }
        idx += 1;
    }
    last
}

fn has_trailing_ptr_method(arg: &[Token], src: &str) -> bool {
    let len = arg.len();
    if len < 4 || !arg[len - 2].is_punct('(') || !arg[len - 1].is_punct(')') {
        return false;
    }
    let mut method_idx = len - 3;
    if arg[method_idx].is_punct('>') {
        let mut depth = 0usize;
        loop {
            if arg[method_idx].is_punct('>') {
                depth += 1;
            } else if arg[method_idx].is_punct('<') {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            if method_idx == 0 {
                return false;
            }
            method_idx -= 1;
        }
        if method_idx < 3
            || !arg[method_idx - 1].is_punct(':')
            || !arg[method_idx - 2].is_punct(':')
        {
            return false;
        }
        method_idx -= 3;
    }
    if method_idx == 0 || !arg[method_idx - 1].is_punct('.') {
        return false;
    }
    matches!(
        arg[method_idx].text(src),
        "as_ptr" | "as_mut_ptr" | "cast" | "cast_const" | "cast_mut"
    )
}

fn is_safe_syscall_type(ty: &[Token], src: &str) -> bool {
    if is_libc_type(ty, src, &["c_long", "c_ulong"]) {
        return true;
    }
    let ty = unwrap_outer_parens(ty);
    ty.len() >= 2
        && ty[0].is_punct('*')
        && (ty[1].is_ident(src, "const") || ty[1].is_ident(src, "mut"))
}

struct LocalBinding<'a> {
    let_idx: usize,
    ty: Option<&'a [Token]>,
    init: Option<&'a [Token]>,
}

fn find_local_let_binding<'a>(
    tokens: &'a [Token],
    before_idx: usize,
    var_name: &str,
    src: &str,
) -> Option<LocalBinding<'a>> {
    let fn_floor = (0..before_idx)
        .rev()
        .find(|&i| tokens[i].is_ident(src, "fn"))
        .unwrap_or(0);

    for let_idx in (fn_floor..before_idx).rev() {
        if !tokens[let_idx].is_ident(src, "let") {
            continue;
        }
        let stmt_end = scan_until_semicolon(tokens, let_idx + 1);
        if stmt_end >= before_idx {
            continue;
        }
        let stmt = &tokens[let_idx + 1..stmt_end];
        if let Some(binding) = match_let_statement(let_idx, stmt, var_name, src) {
            return Some(binding);
        }
    }
    None
}

fn match_let_statement<'a>(
    let_idx: usize,
    stmt: &'a [Token],
    var_name: &str,
    src: &str,
) -> Option<LocalBinding<'a>> {
    let eq_pos = find_top_level_punct(stmt, '=')?;
    let lhs = &stmt[..eq_pos];
    let rhs = &stmt[eq_pos + 1..];
    let (pat, ty) = match find_top_level_punct(lhs, ':') {
        Some(colon) => (&lhs[..colon], Some(&lhs[colon + 1..])),
        None => (lhs, None),
    };

    let pat_clean = if pat.first().is_some_and(|t| t.is_ident(src, "mut")) {
        &pat[1..]
    } else {
        pat
    };
    if pat_clean.len() == 1 && pat_clean[0].is_ident(src, var_name) {
        return Some(LocalBinding {
            let_idx,
            ty,
            init: Some(rhs),
        });
    }

    if pat.len() >= 2 && pat[0].is_punct('(') && find_matching_delim(pat, 0) == Some(pat.len() - 1)
    {
        let pat_elems = split_top_level_commas(&pat[1..pat.len() - 1]);
        let elem_idx = pat_elems.iter().position(|elem| {
            let cleaned = if elem.first().is_some_and(|t| t.is_ident(src, "mut")) {
                &elem[1..]
            } else {
                *elem
            };
            cleaned.len() == 1 && cleaned[0].is_ident(src, var_name)
        })?;
        let elem_ty = ty.and_then(|t| {
            if t.len() >= 2 && t[0].is_punct('(') && find_matching_delim(t, 0) == Some(t.len() - 1)
            {
                split_top_level_commas(&t[1..t.len() - 1])
                    .get(elem_idx)
                    .copied()
            } else {
                None
            }
        });
        let elem_init = if rhs.len() >= 2
            && rhs[0].is_punct('(')
            && find_matching_delim(rhs, 0) == Some(rhs.len() - 1)
        {
            split_top_level_commas(&rhs[1..rhs.len() - 1])
                .get(elem_idx)
                .copied()
        } else {
            None
        };
        return Some(LocalBinding {
            let_idx,
            ty: elem_ty,
            init: elem_init,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

#[test]
fn policy_no_dirent_d_name_as_ptr() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0014 no .d_name. method calls or non-raw references",
        &check_no_d_name_as_ptr(&refs),
    );
}

#[test]
fn policy_sys_syscall_variadic_args_widened() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src/sys");
    paths.extend(collect_rs_files(&root, "tests/common"));
    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0014 syscall variadic argument widening",
        &check_sys_syscall_variadic_args(&refs),
    );
}

#[test]
fn policy_openat_variadic_mode_widened() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src/sys");
    paths.extend(collect_rs_files(&root, "tests/common"));
    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0014 openat 4th variadic mode argument widening",
        &check_openat_variadic_mode_arg(&refs),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_d_name_as_ptr_hazard() {
    let good = r##"
fn f(entry: *const libc::dirent, mut_entry: *mut libc::dirent, flag: bool) {
    let _ = (&raw const (*entry).d_name).cast::<libc::c_char>();
    let _ = (&raw mut (*mut_entry).d_name).cast::<libc::c_char>();
    let _ = &raw const ((*entry).d_name);
    let _ = &raw mut ((*mut_entry).d_name);
    // &(*entry).d_name and (*entry).d_name.len() in comment
    let _ = "&mut (*entry).d_name (*entry).d_name.as_ptr()";
    if flag && unsafe { (*entry).d_name[0] == 0 } {}
}
"##;
    assert!(check_no_d_name_as_ptr(&[("src/sys/fs.rs", good)]).is_empty());

    let bad = r#"
fn f(entry: *const libc::dirent, mut_entry: *mut libc::dirent) {
    let _ = unsafe { (*entry).d_name.as_ptr() };
    let _ = unsafe { (*entry).d_name.len() };
    let _ = unsafe { &(*entry).d_name };
    let _ = unsafe { &mut (*mut_entry).d_name };
    let _ = unsafe { &((*entry).d_name) };
    let _ = unsafe { &entry_val.d_name };
}
"#;
    let violations = check_no_d_name_as_ptr(&[("src/sys/fs.rs", bad)]);
    assert_eq!(violations.len(), 6, "got: {violations:?}");
    assert!(violations[0].contains("src/sys/fs.rs:3"));
    assert!(violations[1].contains("src/sys/fs.rs:4"));
    assert!(violations[2].contains("src/sys/fs.rs:5"));
    assert!(violations[3].contains("src/sys/fs.rs:6"));
    assert!(violations[4].contains("src/sys/fs.rs:7"));
    assert!(violations[5].contains("src/sys/fs.rs:8"));
}

#[test]
fn self_test_libc_syscall_variadic_args() {
    let good = r##"
use libc::syscall;
fn ok(old_fd: i32, new_fd: i32, p: &std::ffi::CStr, buf: &mut u8) {
    // syscall(libc::SYS_renameat2, old_fd) in comment
    let _ = "libc::syscall(libc::SYS_renameat2, old_fd)";
    let (a, b, flags) = (
        old_fd as libc::c_long,
        new_fd as libc::c_long,
        libc::RENAME_NOREPLACE as libc::c_ulong,
    );
    let _ = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            a,
            p.as_ptr(),
            b,
            (&raw mut *buf).cast::<libc::c_void>(),
            flags,
            0 as libc::c_long,
        )
    };
    let _ = unsafe { syscall(libc::SYS_renameat2, a, p.as_ptr()) };
}
"##;
    assert!(check_sys_syscall_variadic_args(&[("src/sys/fs.rs", good)]).is_empty());

    let bad_inline = r#"
use libc::syscall;
fn bad(fd: i32, flags: u32, x: u8) {
    let _ = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd,
            flags as i32,
            (&raw const x) as i32,
        )
    };
    let _ = unsafe { syscall(libc::SYS_renameat2, fd) };
}
"#;
    let violations = check_sys_syscall_variadic_args(&[("tests/common/mod.rs", bad_inline)]);
    assert_eq!(violations.len(), 4, "got: {violations:?}");
    assert!(violations[0].contains("tests/common/mod.rs:7"));
    assert!(violations[1].contains("tests/common/mod.rs:8"));
    assert!(violations[2].contains("tests/common/mod.rs:9"));
    assert!(violations[3].contains("tests/common/mod.rs:12"));

    let bad_local = r#"
fn bad_local(fd: i32) {
    let raw = fd;
    let _ = unsafe { libc::syscall(libc::SYS_renameat2, raw) };
}
"#;
    let local_violations = check_sys_syscall_variadic_args(&[("src/sys/bad.rs", bad_local)]);
    assert_eq!(local_violations.len(), 1, "got: {local_violations:?}");
    assert!(local_violations[0].contains("src/sys/bad.rs:4"));
}

#[test]
fn self_test_openat_variadic_mode_arg() {
    let good = r##"
use libc::openat;
fn ok(dir: i32, name: &std::ffi::CStr, flags: i32, mode: u32) {
    // libc::openat(dir, name.as_ptr(), flags, mode) in comment
    let _ = "openat(dir, name.as_ptr(), flags, 0o600)";
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, mode as libc::c_uint) };
    let _ = unsafe { openat(dir, name.as_ptr(), flags, 0o600 as libc::c_int) };
    let widened: libc::c_uint = mode as libc::c_uint;
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, widened) };
}
"##;
    assert!(check_openat_variadic_mode_arg(&[("src/sys/fs.rs", good)]).is_empty());

    let bad = r#"
use libc::openat;
fn bad(dir: i32, name: &std::ffi::CStr, flags: i32, mode: u32) {
    let raw_mode: libc::mode_t = 0o600;
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, mode) };
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, mode as libc::mode_t) };
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, 0o600) };
    let _ = unsafe { openat(dir, name.as_ptr(), flags, raw_mode) };
    let _ = unsafe { libc::openat(dir, name.as_ptr(), flags, mode as libc::c_uint, 0) };
}
"#;
    let violations = check_openat_variadic_mode_arg(&[("tests/common/mod.rs", bad)]);
    assert_eq!(violations.len(), 5, "got: {violations:?}");
    assert!(violations[0].contains("tests/common/mod.rs:5"));
    assert!(violations[1].contains("tests/common/mod.rs:6"));
    assert!(violations[2].contains("tests/common/mod.rs:7"));
    assert!(violations[3].contains("tests/common/mod.rs:8"));
    assert!(violations[4].contains("tests/common/mod.rs:9"));
}
