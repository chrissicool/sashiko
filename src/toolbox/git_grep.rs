// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::ai::truncator::Truncator;
use crate::toolbox::SashikoToolContext;
use crate::toolbox::command::capped_output;
use crate::toolbox::framework::LlmTool;
use crate::toolbox::utils::{format_git_grep_output, validate_path};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::OnceLock;

pub struct GitGrepTool;

/// Whether this host's git can run `git grep -P`.
///
/// Perl-compatible regular expressions are an optional build feature of git,
/// and a git built without them refuses `-P` outright. There the tool passes
/// patterns as POSIX extended regular expressions and tells the model so. The
/// answer cannot change while the process runs, so it is worked out once.
fn git_has_pcre() -> bool {
    static HAS_PCRE: OnceLock<bool> = OnceLock::new();
    *HAS_PCRE.get_or_init(|| {
        // git compiles the pattern before it looks at a file, so an empty
        // directory is enough: a git with PCRE finds nothing and exits 1, one
        // without it fails before searching. The pattern must not be a plain
        // string, which git matches as fixed text without ever reaching PCRE.
        let Ok(empty) = tempfile::tempdir() else {
            return false;
        };
        crate::git_cmd::in_dir(empty.path())
            .args(["grep", "--no-index", "-q", "-P", "-e", "(?:x)"])
            .output()
            .is_ok_and(|output| output.status.code() == Some(1))
    })
}

#[async_trait]
impl LlmTool<SashikoToolContext> for GitGrepTool {
    fn name(&self) -> &'static str {
        "git_grep"
    }

    fn description(&self) -> &'static str {
        "Search for a pattern in files using git grep at a specific Git revision. Returns matching lines with context."
    }

    fn parameters(&self) -> Value {
        let (pattern_description, is_literal_description) = if git_has_pcre() {
            (
                "Regex or literal pattern to search.",
                "If true, treats pattern as literal fixed string rather than PCRE regex.",
            )
        } else {
            (
                "Pattern to search, or a literal string if is_literal is true. Only POSIX extended regular expressions (ERE) are supported.",
                "If true, treats pattern as literal fixed string rather than POSIX extended regex.",
            )
        };
        json!({
            "type": "object",
            "properties": {
                "revision": { "type": "string", "description": "Git commit SHA or reference to search at." },
                "pattern": { "type": "string", "description": pattern_description },
                "path": { "type": "string", "description": "Relative paths or pathspecs to restrict search (optional). Highly recommended to scope to the modified subsystem directory (e.g. 'net/mptcp/') to avoid extremely expensive tree-wide searches." },
                "context_lines": { "type": "integer", "description": "Context lines to show. Default: 0." },
                "function_context": { "type": "boolean", "description": "If true, show the entire enclosing function or block for each match (-W). Eliminates follow-up file reads when inspecting callers. Default: false." },
                "count_only": { "type": "boolean", "description": "If true, returns file names and match counts only. Recommended for cheap broad searches." },
                "is_literal": { "type": "boolean", "description": is_literal_description }
            },
            "required": ["revision", "pattern"]
        })
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if !obj.contains_key("path") {
                obj.insert("path".to_string(), Value::Null);
            }
            if obj.get("context_lines").is_none_or(Value::is_null) {
                obj.insert("context_lines".to_string(), json!(0));
            }
            if obj.get("function_context").is_none_or(Value::is_null) {
                obj.insert("function_context".to_string(), json!(false));
            }
            if obj.get("count_only").is_none_or(Value::is_null) {
                obj.insert("count_only".to_string(), json!(false));
            }
            if obj.get("is_literal").is_none_or(Value::is_null) {
                obj.insert("is_literal".to_string(), json!(false));
            }
        }
        normalized
    }

    async fn call(&self, args: Value, context: &SashikoToolContext) -> Result<Value> {
        let revision_raw = args["revision"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing revision"))?;
        let revision_virt = context.virtualize_ref(revision_raw);
        let revision = revision_virt.as_str();
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing pattern"))?;
        let path_str = args["path"].as_str();
        let context_lines = args["context_lines"].as_u64().unwrap_or(0) as usize;
        let function_context = args["function_context"].as_bool().unwrap_or(false);
        let count_only = args["count_only"].as_bool().unwrap_or(false);
        let is_literal = args["is_literal"].as_bool().unwrap_or(false);

        if revision.starts_with('-') {
            return Err(anyhow!("Invalid revision: {}", revision));
        }

        let mut cmd = crate::git_cmd::in_dir_async(&context.worktree_path);
        cmd.arg("grep");

        if count_only {
            cmd.arg("-c");
        } else if function_context {
            cmd.arg("-n").arg("-I").arg("-W");
            if context_lines > 0 {
                cmd.arg(format!("-C{}", context_lines));
            }
        } else {
            cmd.arg("-n").arg("-I").arg(format!("-C{}", context_lines));
        }

        if is_literal {
            cmd.arg("-F");
        } else if git_has_pcre() {
            cmd.arg("-P");
        } else {
            cmd.arg("-E");
        }

        cmd.arg("-e").arg(pattern).arg(revision);

        if let Some(p) = path_str
            && p != "."
            && !p.is_empty()
        {
            cmd.arg("--");
            for pathspec in p.split_whitespace() {
                if pathspec.starts_with('-') {
                    return Err(anyhow!("Invalid path parameter: {}", pathspec));
                }
                if pathspec != "." {
                    validate_path(pathspec, &context.worktree_path)?;
                }
                cmd.arg(pathspec);
            }
        }

        let output = capped_output(&mut cmd).await?;
        if !output.is_usable() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if stderr.is_empty() {
                return Ok(Value::String("No matches found.".to_string()));
            }
            return Ok(Value::String(format!("Error: git grep failed: {}", stderr)));
        }

        let content = String::from_utf8_lossy(&output.stdout).to_string();
        let formatted = if count_only {
            let prefix = format!("{}:", revision);
            content
                .lines()
                .map(|line| {
                    if line.starts_with(&prefix) {
                        &line[prefix.len()..]
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let active_files = context.active_patch_files.read().unwrap();
            format_git_grep_output(&content, revision, &active_files)
        };

        let res = Truncator::truncate_sequential(&formatted, 10_000);
        let mut out = res.content;
        if res.truncated {
            out.push_str(
                "\n[Truncated: grep matches exceeded token budget. Narrow your search with path or a more specific pattern.]",
            );
        }

        Ok(Value::String(out))
    }
}
