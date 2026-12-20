//! Workspace filesystem inspection: directory browsing, gitignore-aware file search, and
//! bounded binary-safe file reading.

use std::path::{Path, PathBuf};

use nc_protocol::wire::ops;

use super::{Engine, Error, Result};

impl Engine {
    /// The directories inside `path` (the home directory when `None`).
    pub fn list_dir(&self, path: Option<&Path>) -> Result<ops::DirListing> {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        // `~` is how the apps show the home directory, so accept it back.
        let expanded = path.and_then(|p| p.strip_prefix("~").ok()).map(|rest| {
            home.components()
                .chain(rest.components())
                .collect::<PathBuf>()
        });
        let path = expanded.as_deref().or(path).unwrap_or(&home);
        if !path.is_absolute() {
            return Err(Error::NotFound(format!(
                "absolute path, got {}",
                path.display()
            )));
        }
        let mut dirs: Vec<String> = std::fs::read_dir(path)
            .map_err(|e| Error::NotFound(format!("directory {}: {e}", path.display())))?
            .filter_map(|e| e.ok())
            // Follows symlinks, so a linked directory can be chosen too.
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        dirs.sort_by_key(|n| n.to_lowercase());
        Ok(ops::DirListing {
            path: path.to_string_lossy().into_owned(),
            parent: path.parent().map(|p| p.to_string_lossy().into_owned()),
            home: home.to_string_lossy().into_owned(),
            dirs,
        })
    }

    /// Search files inside `path` (gitignore-aware inside git checkouts) matching `query`.
    pub async fn search_files(
        &self,
        path: &Path,
        query: &str,
        limit: Option<u32>,
    ) -> Result<ops::FileSearchReply> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(Error::NotFound(format!("directory {}", path.display())));
        }
        let inner = self.inner.clone();
        let dir = path.to_path_buf();
        let query = query.to_owned();
        let limit = limit.unwrap_or(30).clamp(1, 100) as usize;
        let files = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut candidates = match inner.git.list_files(&dir) {
                Ok(Some(files)) => files,
                _ => walk_files(&dir, 10_000),
            };
            let q = query.trim().to_lowercase();
            if q.is_empty() {
                candidates.sort();
                candidates.truncate(limit);
                return Ok(candidates);
            }
            let tokens: Vec<&str> = q.split_whitespace().collect();
            let mut scored: Vec<(i32, String)> = candidates
                .into_iter()
                .filter_map(|p| score_path(&p, &tokens).map(|score| (score, p)))
                .collect();
            scored.sort_by(|(sa, pa), (sb, pb)| sb.cmp(sa).then_with(|| pa.cmp(pb)));
            scored.truncate(limit);
            Ok(scored.into_iter().map(|(_, p)| p).collect())
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;
        Ok(ops::FileSearchReply { files })
    }

    /// Read a bounded line range of a file on the server.
    pub fn read_file(
        &self,
        path: &Path,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> Result<ops::FileReadReply> {
        if !path.is_absolute() || !path.is_file() {
            return Err(Error::NotFound(format!("file {}", path.display())));
        }
        const MAX_RAW_BYTES: usize = 2 * 1024 * 1024;
        const MAX_OUT_BYTES: usize = 256 * 1024;
        const MAX_LINES: u32 = 500;
        let meta = std::fs::metadata(path)?;
        let raw_truncated = meta.len() as usize > MAX_RAW_BYTES;
        let bytes = {
            use std::io::Read as _;
            let mut f = std::fs::File::open(path)?;
            let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_RAW_BYTES));
            f.by_ref()
                .take(MAX_RAW_BYTES as u64)
                .read_to_end(&mut buf)?;
            buf
        };
        let probe = &bytes[..bytes.len().min(8192)];
        if probe.contains(&0) {
            return Ok(ops::FileReadReply {
                path: path.to_string_lossy().into_owned(),
                content: String::new(),
                total_lines: 0,
                start_line: 1,
                end_line: 0,
                truncated: false,
                binary: true,
            });
        }
        let text = String::from_utf8_lossy(&bytes);
        let all_lines: Vec<&str> = text.lines().collect();
        let total_lines = all_lines.len() as u32;
        let start = start_line.unwrap_or(1).max(1);
        let wanted_end = end_line
            .unwrap_or_else(|| start.saturating_add(199))
            .min(start.saturating_add(MAX_LINES - 1));
        let end = wanted_end.min(total_lines);
        let mut content = String::new();
        let mut actual_end = start.saturating_sub(1);
        let mut truncated = raw_truncated || end < total_lines;
        if start <= total_lines && start <= end {
            for (idx, line) in all_lines[(start - 1) as usize..end as usize]
                .iter()
                .enumerate()
            {
                if !content.is_empty() && content.len() + line.len() + 1 > MAX_OUT_BYTES {
                    truncated = true;
                    break;
                }
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(line);
                actual_end = start + idx as u32;
            }
        }
        Ok(ops::FileReadReply {
            path: path.to_string_lossy().into_owned(),
            content,
            total_lines,
            start_line: start,
            end_line: actual_end,
            truncated,
            binary: false,
        })
    }
}

/// Fallback bounded file walk for non-git directories, skipping hidden dirs and build caches.
fn walk_files(root: &Path, cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().into_owned());
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

/// Score a relative file path against lowercased query tokens. `None` if any token fails to match.
fn score_path(path: &str, tokens: &[&str]) -> Option<i32> {
    let lower = path.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let mut score = 0i32;
    for tok in tokens {
        if base == *tok {
            score += 200;
        } else if base.starts_with(tok) {
            score += 120;
        } else if base.contains(tok) {
            score += 80;
        } else if lower.contains(tok) {
            score += 40;
        } else if is_subsequence(tok, &lower) {
            score += 15;
        } else {
            return None;
        }
    }
    // Prefer shorter, shallower paths on ties.
    score -= (path.len() as i32) / 4;
    Some(score)
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_scoring_prefers_exact_and_basename_matches() {
        let exact = score_path("crates/server/src/engine.rs", &["engine.rs"]).unwrap();
        let substr = score_path("crates/server/tests/engine.rs", &["engine"]).unwrap();
        let fuzzy = score_path("crates/server/src/listener.rs", &["lsnr"]).unwrap();
        assert!(exact > substr);
        assert!(substr > fuzzy);
        assert!(score_path("crates/server/src/git.rs", &["zzz"]).is_none());
    }
}
