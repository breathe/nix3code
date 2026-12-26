//! Flake privileged-declaration scanning (`host`, `network`, `borrows`) and baseline
//! commit comparison against the last admitted commit.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::{Engine, Error, Result};

/// One privileged check declaration (`host`, `network`, or `borrows`) found in a `.nix` file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PrivilegedDecl {
    pub file: String,
    pub attribute: String,
    pub statement: String,
}

/// Comparison of privileged flake declarations against the last admitted baseline commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationDiff {
    pub baseline_rev: Option<String>,
    pub added_or_changed: Vec<PrivilegedDecl>,
    pub requires_approval: bool,
}

/// Strip `# ...` line comments and `/* ... */` block comments from Nix source while keeping
/// string literals intact so commented lines do not trigger false positives.
fn strip_nix_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_indented_str = false;

    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i] as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if in_indented_str {
            if i + 1 < bytes.len() && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
                if i + 2 < bytes.len() && matches!(bytes[i + 2], b'\'' | b'$' | b'\\') {
                    out.push_str("''");
                    out.push(bytes[i + 2] as char);
                    i += 3;
                    continue;
                }
                in_indented_str = false;
                out.push_str("''");
                i += 2;
                continue;
            }
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
            in_indented_str = true;
            out.push_str("''");
            i += 2;
            continue;
        }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Extract non-benign `host`, `network`, and `borrows` attribute assignments from a Nix file.
/// Assignments like `host = false;`, `network = false;`, `borrows = [];`, `borrows = {};`
/// are treated as non-privileged; everything else (including computed expressions) is flagged.
pub fn scan_nix_privileged_declarations(file: &str, src: &str) -> Vec<PrivilegedDecl> {
    let clean = strip_nix_comments(src);
    let bytes = clean.as_bytes();
    let mut found = BTreeSet::new();

    for attr in ["host", "network", "borrows"] {
        let ab = attr.as_bytes();
        let mut i = 0usize;
        while i + ab.len() <= bytes.len() {
            if &bytes[i..i + ab.len()] == ab {
                let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
                let after = i + ab.len();
                let next_ok = after >= bytes.len() || !is_ident_char(bytes[after]);
                if prev_ok && next_ok {
                    // Skip whitespace after attribute name and check for `=` (not `==`).
                    let mut j = after;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len()
                        && bytes[j] == b'='
                        && (j + 1 >= bytes.len() || bytes[j + 1] != b'=')
                    {
                        let rhs_start = j + 1;
                        let mut k = rhs_start;
                        let mut depth = 0i32;
                        while k < bytes.len() {
                            match bytes[k] {
                                b'{' | b'[' | b'(' => depth += 1,
                                b'}' | b']' | b')' => {
                                    if depth == 0 {
                                        break;
                                    }
                                    depth -= 1;
                                }
                                b';' if depth == 0 => break,
                                _ => {}
                            }
                            k += 1;
                        }
                        let rhs_norm: String = clean[rhs_start..k]
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        let benign = match attr {
                            "host" | "network" => rhs_norm == "false",
                            "borrows" => matches!(rhs_norm.as_str(), "[]" | "[ ]" | "{}" | "{ }"),
                            _ => false,
                        };
                        if !benign && !rhs_norm.is_empty() {
                            found.insert(PrivilegedDecl {
                                file: file.to_owned(),
                                attribute: attr.to_owned(),
                                statement: format!("{attr} = {rhs_norm}"),
                            });
                        }
                    }
                }
            }
            i += 1;
        }
    }

    found.into_iter().collect()
}

/// Compare privileged declarations in `current` against `baseline` (if an admitted baseline exists).
pub fn compare_privileged_declarations(
    baseline_rev: Option<String>,
    baseline: &[PrivilegedDecl],
    current: &[PrivilegedDecl],
) -> DeclarationDiff {
    let base_set: BTreeSet<&PrivilegedDecl> = baseline.iter().collect();
    let added_or_changed: Vec<PrivilegedDecl> = current
        .iter()
        .filter(|d| baseline_rev.is_none() || !base_set.contains(d))
        .cloned()
        .collect();
    let requires_approval = !added_or_changed.is_empty();
    DeclarationDiff {
        baseline_rev,
        added_or_changed,
        requires_approval,
    }
}

fn collect_worktree_nix_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 512 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 512 {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if name_str.starts_with('.')
                || matches!(
                    name_str.as_ref(),
                    "target" | "node_modules" | "build" | "dist" | "DerivedData"
                )
                || name_str.starts_with("result")
            {
                continue;
            }
            collect_worktree_nix_files(&path, depth + 1, out);
        } else if ft.is_file() && name_str.ends_with(".nix") {
            out.push(path);
        }
    }
}

impl Engine {
    /// Compare privileged `*.nix` declarations (`host`, `network`, `borrows`) in `cwd` (either at
    /// explicit commit `rev` or in the current working tree) against the last admitted baseline
    /// (`refs/provable/channel/<target>` or `refs/remotes/origin/<target>`).
    pub fn check_flake_declaration_diff(
        &self,
        cwd: &Path,
        target: &str,
        rev: Option<&str>,
    ) -> Result<DeclarationDiff> {
        let git = &self.inner.git;
        let baseline_rev = git
            .resolve_rev(cwd, &format!("refs/provable/channel/{target}"))
            .or_else(|_| git.resolve_rev(cwd, &format!("refs/remotes/origin/{target}")))
            .ok();

        let mut baseline_decls = Vec::new();
        if let Some(ref base) = baseline_rev
            && let Ok(files) = git.list_nix_files(cwd, base)
        {
            for rel in files {
                if let Ok(Some(text)) = git.show_file(cwd, base, &rel) {
                    baseline_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        }

        let mut current_decls = Vec::new();
        if let Some(target_rev) = rev {
            let files = git
                .list_nix_files(cwd, target_rev)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            for rel in files {
                if let Ok(Some(text)) = git.show_file(cwd, target_rev, &rel) {
                    current_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        } else {
            let mut files = Vec::new();
            collect_worktree_nix_files(cwd, 0, &mut files);
            files.sort();
            for abs in files {
                let rel = abs
                    .strip_prefix(cwd)
                    .unwrap_or(&abs)
                    .to_string_lossy()
                    .into_owned();
                if let Ok(text) = std::fs::read_to_string(&abs) {
                    current_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        }

        Ok(compare_privileged_declarations(
            baseline_rev,
            &baseline_decls,
            &current_decls,
        ))
    }
}
