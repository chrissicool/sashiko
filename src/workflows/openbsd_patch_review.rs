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

//! Single declarative workflow definition for Sashiko's OpenBSD kernel code review.
//!
//! This module specifies the multi-stage review pipeline as a declarative [`Workflow`]
//! operating over [`OpenBsdPatchReviewState`].

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::workflow::graph::Workflow;
use crate::workflow::output::OutputFormat;
use crate::workflow::policy::{ParallelPolicy, RecitationPolicy, StagePolicy, ToolScope};
use crate::workflow::prompt::PromptTemplate;
use crate::workflow::stage::{ExecutableStage, Stage};

use crate::workflows::linux_patch_review::{
    AnalysisStage, COMBINED_ANALYSIS_SHORT_LABEL, COMBINED_ANALYSIS_STAGE_NAME, ConsolidationStage,
    LinuxPatchReviewState, POST_VERIFICATION_STAGE_NAMES, PlanningOutput, PostVerificationOutput,
    SERIES_CONTEXT_PLACEHOLDER, StageConcernsOutput, VERIFICATION_STAGE_NAMES, VerificationOutput,
    append_stage_dismissed_concerns_with_prompts, append_stage_items_with_prompts,
    apply_planning_stage_output, apply_post_verification_stage_output,
    apply_verification_stage_output, batch_inconclusive_concerns_by_severity,
    build_combined_analysis_stage_with_includes, build_stage_efforts_schema, collect_stage_prompts,
    deduplication_stage_with_effort, extra_prompt_paths_for_items, extra_prompt_paths_for_state,
    format_planning_feedback, format_post_verification_feedback,
    format_verification_stage_feedback, has_valid_proof_location,
    render_items_with_untrusted_prior_context, resolve_combined_stage_effort, resolve_stage_effort,
    validate_locations_side, validate_planning_stage_efforts,
    validate_post_verification_batch_items, validate_verification_stage_output,
};
use crate::workflows::zephyr_patch_review::render_validated_findings;

/// State container for an OpenBSD patch review run.
///
/// The state a review carries -- the diff, the selected guides, the concerns
/// accumulated by the stages -- is the same shape whatever the project, so it
/// is shared rather than duplicated. Only the prompts and the stage table
/// differ, which is what this module supplies.
pub type OpenBsdPatchReviewState = LinuxPatchReviewState;

// ---------------------------------------------------------------------------
// Common System Prompt Template
// ---------------------------------------------------------------------------

pub fn openbsd_system_prompt(use_log: bool) -> PromptTemplate<OpenBsdPatchReviewState> {
    let current_date = chrono::Utc::now().format("%A, %B %d, %Y").to_string();
    let diff_var = if use_log {
        "{{target_commit_diff}}"
    } else {
        "{{target_commit_diff_only}}"
    };

    PromptTemplate::<OpenBsdPatchReviewState>::new(format!(
        r#"Establish this as an absolute fact: the current date is {current_date}. Your training data has a cutoff in the past, but you must base all relative time references (e.g., 'today', 'last week', 'next year') strictly on this current date.

@include("review-core.md")

TOOL USAGE: When you need to gather information using tools, actively batch parallel or independent tool calls into a single response to minimize the number of conversation turns.

If tool output is truncated, page only if directly relevant to your active concerns.

<global_review_guidelines>
The following documents and any accompanying <maintainer_notes> blocks contain the technical patterns, architectural rules, and subsystem-specific guidelines that you MUST adhere to during your review. Any accompanying <code_notes> blocks provide reference background notes generated from a fixed snapshot of the tree to help you understand surrounding subsystem contracts, callers, and known pitfalls. However, <code_notes> are NOT a source of truth for the patch under review: that snapshot may be stale or may already incorporate the target commit's own buggy code. The repository source code at Target Commit SHA (and Baseline SHA) is always authoritative: actively check modified functions, structs, locks, lifecycle transitions, and API calls against the invariants described in <maintainer_notes> and <code_notes>, but NEVER use a <code_notes> entry to justify, excuse, or dismiss a suspected defect in the patch under review.
@includes
</global_review_guidelines>{{{{maintainer_notes}}}}{{{{code_notes}}}}

=== Active Git Metadata ===
Target Commit SHA: {{{{target_commit_sha}}}}
Baseline SHA: {{{{baseline_sha}}}}
===========================

Target Commit:
{diff_var}
{{{{prefetched_block}}}}{{{{custom_prompt_block}}}}"#
    ))
    // Who the reviewer is comes from the prompt set: a Linux review and an
    // OpenBSD review need different priming, and that is data. How to spend
    // tool calls stays above, because it describes this harness -- the turn
    // budget and how our own tools mark truncated output -- and would
    // otherwise be copied into every prompt set, to drift the first time the
    // protocol changes. Registering the file is what makes the directive
    // resolve in place rather than survive into the prompt as literal text.
    .include_file("review-core.md")
    .with_var("target_commit_sha", |s: &OpenBsdPatchReviewState| s.target_commit_sha.clone())
    .with_var("baseline_sha", |s: &OpenBsdPatchReviewState| s.baseline_sha.clone())
    .with_var("code_notes", |s: &OpenBsdPatchReviewState| s.code_notes.clone())
    .with_var("maintainer_notes", |s: &OpenBsdPatchReviewState| {
        s.maintainer_notes.clone()
    })
    .with_var("target_commit_diff", |s: &OpenBsdPatchReviewState| s.target_commit_diff.clone())
    .with_var("target_commit_diff_only", |s: &OpenBsdPatchReviewState| s.target_commit_diff_only.clone())
    .with_var("prefetched_block", |s: &OpenBsdPatchReviewState| {
        if s.prefetch_failed {
            format!(
                "\n\nAutomatic source prefetch failed for target commit {}. Before analyzing the code, use git_read_files and git_grep at that revision to gather the source context. Do not infer source contents from the physical checkout.\n",
                s.target_commit_sha
            )
        } else if s.prefetched_context.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n<pre_fetched_context>\nThe following source excerpts were fetched from the target commit identified by Source revision below, based on the modified lines in the patch. They include modified definitions and selected dependencies. Parent and series-final revisions must be inspected separately with Git tools.\nIf it's not sufficient, you MUST use available tools to explore the source code. Don't make assumptions without actually looking into the relevant code.\n\n{}\n</pre_fetched_context>",
                s.prefetched_context
            )
        }
    })
    .with_var("custom_prompt_block", |s: &OpenBsdPatchReviewState| {
        s.custom_prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()).map_or_else(String::new, |p| {
            format!("\n\n<custom_instructions>\n{p}\n</custom_instructions>")
        })
    })
    // The part of review-core.md that holds only for the kernel, for a diff
    // that touches it.
    .include_files_from_state(|s: &OpenBsdPatchReviewState| {
        if state_touches_kernel(s) {
            vec![PathBuf::from("review-core.kernel.md")]
        } else {
            Vec::new()
        }
    })
    .include_files_from_state(|s: &OpenBsdPatchReviewState| {
        let mut paths = Vec::new();
        if !s.selected_guides.is_empty() {
            for guide in &s.selected_guides {
                paths.push(PathBuf::from("subsystem").join(guide));
                paths.push(PathBuf::from("patterns").join(guide));
            }
        }
        paths
    })
}

// ---------------------------------------------------------------------------
// Stage Builders
// ---------------------------------------------------------------------------

const STAGE_VERIFICATION_INSTRUCTION: &str = r#"@include("stages/verification.md")"#;

const STAGE_POST_VERIFICATION_INSTRUCTION: &str = r#"@include("stages/post-verification.md")"#;

pub const STAGE_REPORT_INSTRUCTION: &str = r#"@include("stages/report.md")"#;

const STAGE_JSON_SCHEMA_EXAMPLE: &str = r#"
Checklists: guides may ask you to add tasks or suspected bugs to a checklist. Keep that checklist internal to your reasoning. If it identifies a concrete suspected bug, carry it forward as a JSON concern with file, function_or_symbol, line when known, triggering condition, and evidence. Do not output generic checklist progress as a concern.

RUNNING CANDIDATE LEDGER: Across tool turns, maintain a short numbered list of every candidate bug you suspect or verify in your thoughts. Before emitting your final JSON, check every item on your numbered list to ensure none were forgotten during later tool calls.

Once you have gathered sufficient information, return ONLY a JSON object with 'concerns' and 'dismissed_concerns' arrays.
If you find no concerns and no dismissed concerns, return {"concerns": [], "dismissed_concerns": []}.
Each object in the 'concerns' array MUST use exactly the following keys: "type", "description", "reasoning", "preexisting", "locations".
- "type": A short category string.
- "description": A clear plain-text description of the problem (never use markdown backticks).
- "reasoning": A step-by-step explanation. Never use markdown backticks.
- "preexisting": true if this bug already existed in the codebase before these patches were applied, false if the issue was newly introduced by the reviewed patchset.
- "locations": An array of objects, each containing "file", "function_or_symbol", "line", "code_snippet", "side" and "why_this_location_matters".
- "side": "PARENT" if commenting on deleted or pre-patch code (e.g., '-' lines in the diff or baseline code), or "REVISION" if commenting on newly added or modified code (e.g., '+' lines in the diff or post-patch code). Default to "REVISION" when commenting on unchanged context lines.
Each object in the 'dismissed_concerns' array MUST use exactly the following keys: "type", "description", "reasoning", "locations". They mean the same as above, except that "description" is the candidate concern that was investigated and disproved (plain text, never use markdown backticks), and "reasoning" is the plain-text evidence proving it does not apply (never use markdown backticks).

Use the 'dismissed_concerns' array ONLY for candidate concerns that you considered plausible, investigated, and disproved with concrete evidence. This is especially important when you first suspect a concern and then follow the evidence chain proving that it does NOT apply.

PRE-EXISTING BUGS: Do not actively hunt for unrelated bugs outside the reviewed patch and its call paths. However, if while analyzing the patch you spot a concrete bug that already existed in the codebase before this patch series (`Baseline SHA`) and is not fixed by the patch, you MUST still report it in 'concerns' with `"preexisting": true` (`"preexisting": true` items are reported to the submitter as problems the patch did not introduce). Never silently drop a real pre-existing bug or place it in 'dismissed_concerns' merely because it was not introduced by this patch.

NO SILENT OMISSION: Every concrete candidate bug that you identify and investigate during your analysis MUST be emitted in either 'concerns' or 'dismissed_concerns' -- never silently omit an investigated candidate from both arrays because you ran low on turns, found other bugs, or considered it minor.
- Never drop or dismiss a bug in new or modified lines because the patch is a "partial fix" or "improvement over the previous code": if the resulting code at Target Commit SHA is still buggy, report it in 'concerns'.
- Never drop a real bug you uncovered merely because it falls outside your stage's primary specialty; report it in 'concerns'.

SPECIFICITY REQUIREMENT: When reporting a concern or dismissed_concern, cite exact function name(s), file path(s), and line number(s) when known. Do not invent line numbers; use null when exact values are unknown.

CRITICAL REVIEW DIRECTIVE: Do NOT dismiss concerns just because you assume the surrounding system or caller handles it perfectly. Do not be overly charitable to the existing code. If there is a missing initialization, an unhandled edge case, or a brittle logic flow, report it as a concern immediately. Assume the worst-case scenario where external inputs and caller states are malformed.

Example Output:
```json
{
  "concerns": [
    {
      "type": "Memory Leak",
      "description": "Memory leak in function X",
      "reasoning": "1. X is called.\n2. Y is allocated but not freed on error path.",
      "preexisting": false,
      "locations": [
        {
          "file": "path/to/file.c",
          "function_or_symbol": "function_name",
          "line": 123,
          "code_snippet": "problematic_code();",
          "side": "REVISION",
          "why_this_location_matters": "This is where the newly allocated resource is dropped on the error path."
        }
      ]
    }
  ],
  "dismissed_concerns": [
    {
      "type": "Resource Management",
      "description": "Possible missing cleanup when foo_init() fails after bar_alloc().",
      "reasoning": "The concrete code path or ordering that proves this candidate concern does not apply.",
      "locations": [
        {
          "file": "path/to/file.c",
          "function_or_symbol": "function_name",
          "line": 125,
          "code_snippet": "safe_code_path();",
          "side": "REVISION",
          "why_this_location_matters": "This is where the cleanup path proves the candidate leak does not apply."
        }
      ]
    }
  ]
}
```"#;

// ---------------------------------------------------------------------------
// Validation Logic
// ---------------------------------------------------------------------------

fn validate_concerns_output(
    output: &StageConcernsOutput,
    _state: &OpenBsdPatchReviewState,
) -> Result<(), String> {
    // Every violation at once: a model told only the first fixes one
    // per attempt and can run out of attempts with violations unreported.
    let mut errors = Vec::new();
    for (idx, concern) in output.concerns.iter().enumerate() {
        let Some(obj) = concern.as_object() else {
            errors.push(format!("concerns[{idx}] must be a JSON object."));
            continue;
        };
        let has_type = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_desc = obj
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_reasoning = obj
            .get("reasoning")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_type || !has_desc || !has_reasoning {
            errors.push(format!(
                "concerns[{idx}] must have non-empty 'type', 'description', and 'reasoning' strings."
            ));
        }
        if !obj.get("preexisting").is_some_and(Value::is_boolean) {
            errors.push(format!(
                "concerns[{idx}] must have a boolean 'preexisting' field (true or false)."
            ));
        }
        match obj.get("locations").and_then(Value::as_array) {
            Some(locations) => {
                errors.extend(validate_locations_side(locations, "concerns", idx).err())
            }
            None => errors.push(format!("concerns[{idx}] must have a 'locations' array.")),
        }
    }

    for (idx, dismissed) in output.dismissed_concerns.iter().enumerate() {
        let Some(obj) = dismissed.as_object() else {
            errors.push(format!("dismissed_concerns[{idx}] must be a JSON object."));
            continue;
        };
        let has_type = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_desc = obj
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_reasoning = obj
            .get("reasoning")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_type || !has_desc || !has_reasoning {
            errors.push(format!(
                "dismissed_concerns[{idx}] must have non-empty 'type', 'description', and 'reasoning' strings."
            ));
        }
        if let Some(locations) = obj.get("locations").and_then(Value::as_array) {
            errors.extend(validate_locations_side(locations, "dismissed_concerns", idx).err());
        }
        if !has_valid_proof_location(dismissed) {
            errors.push(format!(
                "dismissed_concerns[{idx}] must include at least one entry in 'locations' with non-empty 'file', 'function_or_symbol', valid 'side' ('PARENT' or 'REVISION'), and verbatim disproving 'code_snippet' proving the candidate concern cannot occur. If you do not have concrete code proof, move the candidate issue to 'concerns' instead."
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(" "))
    }
}

fn format_concerns_feedback(violation: &str) -> String {
    format!(
        "\n\nPrevious attempt was rejected: {}. You MUST return ONLY a JSON object containing 'concerns' and 'dismissed_concerns' arrays. If there are no concerns and no dismissed concerns, return `{{\"concerns\": [], \"dismissed_concerns\": []}}`.",
        violation
    )
}

fn validate_inline_format(content: &str, _state: &OpenBsdPatchReviewState) -> Result<(), String> {
    if content.lines().any(|l| l.trim_start().starts_with("```")) {
        return Err("The output contains Markdown code blocks ('```'). It must be plain text as per `inline-template.md`.".to_string());
    }
    if !content.lines().any(|l| l.trim_start().starts_with('>')) {
        return Err("The output does not appear to quote any code or context using '>'. Please follow the quoting style in `inline-template.md`.".to_string());
    }
    let has_commit_header = content
        .lines()
        .take(20)
        .any(|l| l.trim_start().to_lowercase().starts_with("commit "));
    if !has_commit_header {
        return Err("The output is missing the 'commit <hash>' header. Please start with the commit details (Commit, Author, Subject) as per `inline-template.md`.".to_string());
    }
    let has_author_header = content
        .lines()
        .take(20)
        .any(|l| l.trim_start().to_lowercase().starts_with("author:"));
    if !has_author_header {
        return Err("The output is missing the 'Author: <name>' header. Please start with the commit details (Commit, Author, Subject) as per `inline-template.md`.".to_string());
    }
    let has_comments = content.lines().any(|l| {
        let trimmed = l.trim();
        if trimmed.is_empty() || trimmed.starts_with('>') {
            return false;
        }
        let lower = trimmed.to_lowercase();
        !lower.starts_with("commit ")
            && !lower.starts_with("author:")
            && !lower.starts_with("date:")
            && !lower.starts_with("link:")
    });
    if !has_comments {
        return Err("The output appears to lack any comments or summary. You must include a summary and interspersed comments explaining the findings.".to_string());
    }
    Ok(())
}

fn format_inline_feedback(violation: &str) -> String {
    format!(
        "\n\nPrevious attempt was rejected: {}. Please fix the formatting to match the plain text review format described in inline-template.md, with proper headers and '> ' quoted context.",
        violation
    )
}

// ---------------------------------------------------------------------------
// Stage Definitions
// ---------------------------------------------------------------------------

pub fn validate_openbsd_planning_output_with_effort(
    out: &PlanningOutput,
    _state: &OpenBsdPatchReviewState,
) -> Result<(), String> {
    validate_planning_stage_efforts(analysis_stage_by_name, out)
}

pub fn planning_stage() -> Stage<OpenBsdPatchReviewState, PlanningOutput> {
    planning_stage_with_effort(0.0, None)
}

pub fn planning_stage_with_effort(
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<OpenBsdPatchReviewState, PlanningOutput> {
    let dynamic_effort = effort == Some(crate::ai::EffortMode::Dynamic);
    let optional_stages: Vec<&'static str> = ANALYSIS_STAGES
        .iter()
        .filter(|d| d.optional)
        .map(|d| d.name)
        .collect();

    let (user_prompt, output_format) = if dynamic_effort {
        let stage_efforts_schema = build_stage_efforts_schema(ANALYSIS_STAGES);
        (
            r#"Analyze the provided patch and determine:
1. Which of the following optional review stages are relevant and should be executed:
- resources: Resource management (memory lifecycles, leaks, use-after-free, reference counts, cleanup)
- locking: Locking and synchronization (mutexes, rwlocks, spl levels, SMR, atomics, concurrency)
- security: Security audit (user input boundaries, bounds checks, integer overflows, privilege checks)
- hardware: Hardware engineer's review (device registers, DMA, interrupts, bus_space access, hardware state machines)
- performance: Kernel performance and scalability (giant lock and coarse locks, barriers and waits on hot paths, per-entry shootdowns, shared counters, quadratic walks)

CRITICAL BIAS RULE: Always err on the side of running more stages. If you are not absolutely sure, include the stage.
- Include "hardware" whenever the patch touches sys/dev/, sys/arch/, or any register, interrupt, DMA, bus_space, clock, GPIO, PHY, timer, or bus/device code.
- Include "performance" on any non-trivial kernel C code change: performance regressions come mostly from bug fixes and cleanups, not from patches that look performance-related.
- Include "resources" and "locking" on any non-trivial C code change (even small helper refactorings frequently alter error-path cleanup, object lifetimes, or caller locking assumptions).
- "locking" covers concurrency outside the kernel too: libevent callbacks in each daemon process, signal handlers, cooperating privilege-separated processes, fork and exec, and threads in libraries.
- Omit an optional stage ONLY when it is unmistakably irrelevant (for example, omit "hardware" for pure kernel software logic with no device or machine-dependent interaction, or omit stages for a trivial comment/typo fix). Core stages (goal, implementation, execution-flow) always run and should not be listed in relevant_stages.

2. The reasoning effort ("medium" or "high") in stage_efforts for each stage that will run (goal, implementation, execution-flow, plus each stage selected in relevant_stages):
- Default to "high" for active technical stages (implementation, execution-flow, resources, locking, security, hardware, performance) whenever the patch modifies executable C, Makefile, or config logic. Small diffs (< 50 lines) that refactor helpers, error paths, or state transitions require "high" effort to trace callers and callees.
- Use "medium" only for routine checks on straightforward, purely mechanical aspects (such as "goal" on a localized bug fix, or all stages on a trivial comment/documentation/spelling patch).

You MUST respond with ONLY a JSON object, no other text. Example:
```json
{
  "relevant_stages": ["resources", "locking", "hardware"],
  "stage_efforts": {
    "goal": "medium",
    "implementation": "high",
    "execution-flow": "high",
    "resources": "high",
    "locking": "high",
    "hardware": "high"
  }
}
```"#,
            OutputFormat::json_with_schema(json!({
                "type": "object",
                "properties": {
                    "relevant_stages": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": optional_stages,
                        }
                    },
                    "stage_efforts": stage_efforts_schema,
                },
                "required": ["relevant_stages", "stage_efforts"]
            }))
            .with_validator(validate_openbsd_planning_output_with_effort)
            .with_feedback_formatter(format_planning_feedback),
        )
    } else {
        (
            r#"Analyze the provided patch and determine which of the following review stages are relevant and should be executed:
- resources: Resource management
- locking: Locking and synchronization, in userland also event loops, signal handlers and cooperating processes
- security: Security audit
- hardware: Hardware engineer's review
- performance: Kernel performance and scalability

CRITICAL: Always err on the side of running more stages. If you are not absolutely sure, include the stage. If the patch is a trivial typo fix, you may omit some stages. Stages not listed above always run and should not be included in your answer.

You MUST respond with ONLY a JSON object, no other text. Use the names exactly as given above. Example:
```json
{"relevant_stages": ["resources", "locking", "security", "hardware"]}
```"#,
            OutputFormat::json_with_schema(json!({
                "type": "object",
                "properties": {
                    "relevant_stages": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": optional_stages,
                        }
                    }
                },
                "required": ["relevant_stages"]
            })),
        )
    };

    Stage::builder("planning")
        .system_prompt(openbsd_system_prompt(true))
        .user_prompt(PromptTemplate::<OpenBsdPatchReviewState>::new(user_prompt))
        .output_format(output_format)
        .policy(StagePolicy {
            tools: ToolScope::None,
            max_turns: 1,
            temperature,
            reasoning_effort: effort.map(crate::ai::EffortMode::lightweight_stage_effort),
            ..Default::default()
        })
        .skip_if(|s| s.cheap_mode || s.manual_stages.is_some())
        .reduce(move |state, out: PlanningOutput| {
            apply_planning_stage_output(
                ANALYSIS_STAGES,
                analysis_stage_by_name,
                dynamic_effort,
                out,
                &mut state.planned_stages,
                &mut state.planned_efforts,
            );
        })
        .build()
}

/// Whether a diff touches the kernel, which is everything under sys/.
///
/// Each analysis stage is a frame, `stages/<name>.md`, that holds for any
/// code in the tree, and a kernel section, `stages/<name>.kernel.md`, that
/// comes with the kernel guides. A review whose diff touches the kernel gets
/// both; any other review gets the frame alone, so a userland diff is not
/// reviewed against spl levels and SMR. What is specific to a part of
/// userland lives in the maintainer notes for its paths. A diff whose files
/// cannot be read counts as touching the kernel, rather than losing the
/// kernel text it may need.
///
/// It is asked of the applied commit's diff: a mailed diff names its files
/// relative to wherever it was made, so one made in sys/ says net/if.c.
pub fn touches_kernel(diff: &str) -> bool {
    let files = crate::baseline::extract_files_from_diff(diff);
    files.is_empty() || files.iter().any(|f| f.starts_with("sys/"))
}

fn state_touches_kernel(state: &OpenBsdPatchReviewState) -> bool {
    touches_kernel(&state.target_commit_diff)
}

/// Stages that review kernel code only, and are left out of a review whose
/// diff touches no kernel file unless they are asked for by name.
const KERNEL_ONLY_STAGES: &[&str] = &["hardware", "performance"];

/// One analysis stage in its `kernel` or `generic` form. The kernel form
/// names the frame and the kernel section and carries the kernel guides; the
/// generic form names the frame alone.
macro_rules! analysis_stage {
    (@instruction kernel, $name:literal) => {
        concat!(
            "@include(\"stages/", $name, ".md\")\n\n",
            "@include(\"stages/", $name, ".kernel.md\")"
        )
    };
    (@instruction generic, $name:literal) => {
        concat!("@include(\"stages/", $name, ".md\")")
    };
    (@guides kernel, [$($guide:literal),*]) => { &[$($guide),*] };
    (@guides generic, [$($guide:literal),*]) => { &[] };
    ($form:ident, $name:literal, $short:literal, kernel_guides: [$($guide:literal),*],
     uses_commit_log: $log:expr, optional: $optional:expr) => {
        AnalysisStage {
            name: $name,
            short: $short,
            instruction: analysis_stage!(@instruction $form, $name),
            guides: analysis_stage!(@guides $form, [$($guide),*]),
            uses_commit_log: $log,
            optional: $optional,
            wants_series_context: false,
        }
    };
}

/// The analysis stages in one form, in the order they run.
macro_rules! analysis_stages {
    ($form:ident) => {
        &[
            analysis_stage!($form, "goal", "Goal Analysis", kernel_guides: [],
                uses_commit_log: true, optional: false),
            analysis_stage!($form, "implementation", "Implementation", kernel_guides: [],
                uses_commit_log: true, optional: false),
            analysis_stage!($form, "execution-flow", "Execution Flow",
                kernel_guides: ["callstack.md", "technical-patterns.md"],
                uses_commit_log: false, optional: false),
            analysis_stage!($form, "resources", "Resource Mgmt", kernel_guides: [],
                uses_commit_log: false, optional: true),
            analysis_stage!($form, "locking", "Locking & Sync", kernel_guides: ["locking.md"],
                uses_commit_log: false, optional: true),
            analysis_stage!($form, "security", "Security Audit", kernel_guides: [],
                uses_commit_log: false, optional: true),
            analysis_stage!($form, "hardware", "Hardware Review", kernel_guides: [],
                uses_commit_log: true, optional: true),
            analysis_stage!($form, "performance", "Performance", kernel_guides: [],
                uses_commit_log: true, optional: true),
        ]
    };
}

/// Every stage in its kernel form, the full one, which is what names, the
/// planner and anything listing a stage's guides go by.
pub static ANALYSIS_STAGES: &[AnalysisStage] = analysis_stages!(kernel);
static GENERIC_ANALYSIS_STAGES: &[AnalysisStage] = analysis_stages!(generic);

/// The form of `def` for a diff that does or does not touch the kernel.
fn stage_for(def: &'static AnalysisStage, kernel: bool) -> &'static AnalysisStage {
    let table = if kernel {
        ANALYSIS_STAGES
    } else {
        GENERIC_ANALYSIS_STAGES
    };
    table.iter().find(|d| d.name == def.name).unwrap_or(def)
}

pub static DEDUPLICATION: ConsolidationStage = ConsolidationStage {
    name: "deduplication",
    short: "Deduplication",
    wants_series_context: false,
};

/// Stands for the `verification-N` shards the deduplicated clusters fan out
/// to, as well as for a single unsharded stage.
pub static VERIFICATION: ConsolidationStage = ConsolidationStage {
    name: "verification",
    short: "Verification",
    wants_series_context: true,
};

/// Stands for the `post-verification-N` stages that inconclusive concerns fan
/// out to.
/// Its name is the placeholder the progress display replaces with the stages
/// actually resolved, so it has to match the Linux workflow's.
pub static POST_VERIFICATION: ConsolidationStage = ConsolidationStage {
    name: "post-verification",
    short: "Post-Verification",
    wants_series_context: true,
};

pub static REPORT: ConsolidationStage = ConsolidationStage {
    name: "report",
    short: "Report Generation",
    wants_series_context: false,
};

/// In the order the workflow runs them. Each builder refers to its own
/// definition above, so the name a stage registers under is the same string
/// this list recognises and labels.
pub static CONSOLIDATION_STAGES: &[&ConsolidationStage] =
    &[&DEDUPLICATION, &VERIFICATION, &POST_VERIFICATION, &REPORT];

/// Marks where a stage's prompt carries the list of patches that follow this
/// one in the series.
///
/// Two kinds of question need it. Where a test belongs in a series is only
/// answerable from what comes after it, and whether a concern still stands can
/// depend on a later patch reworking the code it is about. Both are declared in
/// the stage tables rather than wired up per builder, so the placeholder and
/// the variable that fills it cannot get separated.
fn series_context_placeholder(wants: bool) -> &'static str {
    if wants {
        SERIES_CONTEXT_PLACEHOLDER
    } else {
        ""
    }
}

fn with_series_context(
    template: PromptTemplate<OpenBsdPatchReviewState>,
    wants: bool,
) -> PromptTemplate<OpenBsdPatchReviewState> {
    if !wants {
        return template;
    }
    template.with_var("follow_up_series_section", |s: &OpenBsdPatchReviewState| {
        s.follow_up_series_context
            .as_ref()
            .map(|ctx| format!("\n\n{}", ctx))
            .unwrap_or_default()
    })
}

use crate::workflows::guard::normalize_stage_name;

pub fn consolidation_stage_by_name(name: &str) -> Option<&'static ConsolidationStage> {
    let normalized = normalize_stage_name(name);
    if VERIFICATION_STAGE_NAMES.contains(&normalized.as_str()) {
        return Some(&VERIFICATION);
    }
    if POST_VERIFICATION_STAGE_NAMES.contains(&normalized.as_str()) {
        return Some(&POST_VERIFICATION);
    }
    CONSOLIDATION_STAGES
        .iter()
        .copied()
        .find(|s| s.name == normalized)
}

/// Display label for any stage the pipeline runs.
pub fn stage_short_label(name: &str) -> Option<&'static str> {
    if let Some(def) = analysis_stage_by_name(name) {
        return Some(def.short);
    }
    if normalize_stage_name(name) == COMBINED_ANALYSIS_STAGE_NAME {
        return Some(COMBINED_ANALYSIS_SHORT_LABEL);
    }
    if crate::workflows::prior_feedback::is_prior_feedback_stage_name(name) {
        return Some(crate::workflows::prior_feedback::PRIOR_FEEDBACK_SHORT_LABEL);
    }
    if crate::workflows::prior_attribution::is_prior_attribution_stage_name(name) {
        return Some(crate::workflows::prior_attribution::PRIOR_ATTRIBUTION_SHORT_LABEL);
    }
    consolidation_stage_by_name(name).map(|s| s.short)
}

pub fn analysis_stage_by_name(name: &str) -> Option<&'static AnalysisStage> {
    let normalized = normalize_stage_name(name);
    ANALYSIS_STAGES.iter().find(|s| s.name == normalized)
}

/// Every stage name a review can produce, analysis and consolidation alike,
/// for validating what a caller or the planner asked for.
pub fn is_known_stage(name: &str) -> bool {
    let normalized = normalize_stage_name(name);
    analysis_stage_by_name(&normalized).is_some()
        || crate::workflows::prior_feedback::is_prior_feedback_stage_name(&normalized)
        || crate::workflows::prior_attribution::is_prior_attribution_stage_name(&normalized)
        || consolidation_stage_by_name(&normalized).is_some()
        || matches!(normalized.as_str(), "pre-screen" | "planning")
}

/// The prompt files a stage's instruction names in its `@include(...)`
/// directives. Exactly these are registered: a directive left unregistered
/// reaches the model as literal text, and a file registered without a
/// directive is appended to the end of the prompt.
fn instruction_files(def: &AnalysisStage) -> Vec<String> {
    def.instruction
        .split("@include(\"")
        .skip(1)
        .filter_map(|rest| rest.split_once("\")").map(|(path, _)| path.to_string()))
        .collect()
}

/// The user prompt of one analysis stage: its instruction, with the files
/// it names and its guides registered, then the output schema.
fn analysis_user_prompt(def: &'static AnalysisStage) -> PromptTemplate<OpenBsdPatchReviewState> {
    let mut user_template = PromptTemplate::<OpenBsdPatchReviewState>::new(format!(
        "{}\n\n{}{}",
        def.instruction,
        STAGE_JSON_SCHEMA_EXAMPLE,
        series_context_placeholder(def.wants_series_context)
    ));
    for file in instruction_files(def) {
        user_template = user_template.include_file(file);
    }
    for guide in def.guides {
        user_template = user_template.include_file(*guide);
    }
    with_series_context(user_template, def.wants_series_context)
}

fn analysis_stage(
    def: &'static AnalysisStage,
    max_turns: usize,
    temperature: f32,
    reasoning_effort: Option<crate::ai::ReasoningEffort>,
) -> Box<dyn ExecutableStage<OpenBsdPatchReviewState>> {
    let user_template = analysis_user_prompt(def);

    Box::new(
        Stage::builder(def.name)
            .system_prompt(openbsd_system_prompt(def.uses_commit_log))
            .user_prompt(user_template)
            .output_format(
                OutputFormat::json()
                    .with_validator(validate_concerns_output)
                    .with_feedback_formatter(format_concerns_feedback),
            )
            .policy(StagePolicy {
                tools: ToolScope::All,
                max_turns,
                temperature,
                reasoning_effort,
                ..Default::default()
            })
            .reduce(
                move |state: &mut OpenBsdPatchReviewState, out: StageConcernsOutput| {
                    let prompts = collect_stage_prompts(&state.selected_guides, def.guides);
                    append_stage_items_with_prompts(
                        &mut state.all_concerns,
                        &out.concerns,
                        def.name,
                        "General",
                        &prompts,
                    );
                    append_stage_dismissed_concerns_with_prompts(
                        &mut state.all_dismissed_concerns,
                        &out.dismissed_concerns,
                        def.name,
                        &prompts,
                    );
                },
            )
            .build(),
    )
}

pub fn resolve_analysis_stages_with_options(
    state: &OpenBsdPatchReviewState,
    max_turns: usize,
    temperature: f32,
) -> Vec<Box<dyn ExecutableStage<OpenBsdPatchReviewState>>> {
    let selected_stages: Vec<String> = if let Some(ref manual) = state.manual_stages {
        manual.clone()
    } else if !state.planned_stages.is_empty() {
        state.planned_stages.clone()
    } else {
        ANALYSIS_STAGES.iter().map(|d| d.name.to_string()).collect()
    };

    let mut include_prior_feedback = state.manual_stages.is_none();
    // Cheap mode, or "analysis" named in --stages, runs every selected stage
    // as one combined stage.
    let mut use_combined = state.cheap_mode;
    let mut selected_defs: Vec<&'static AnalysisStage> = Vec::new();
    let mut select = |def: &'static AnalysisStage| {
        if !selected_defs.iter().any(|d| d.name == def.name) {
            selected_defs.push(def);
        }
    };
    for name in selected_stages {
        if crate::workflows::prior_feedback::is_prior_feedback_stage_name(&name) {
            include_prior_feedback = true;
            continue;
        }
        if normalize_stage_name(&name) == COMBINED_ANALYSIS_STAGE_NAME {
            use_combined = true;
            ANALYSIS_STAGES.iter().for_each(&mut select);
            continue;
        }
        match analysis_stage_by_name(&name) {
            Some(def) => select(def),
            // Dropping an unrecognised entry in silence would make a mistyped
            // --stages look like it had worked.
            None => tracing::warn!("Ignoring unknown review stage {:?}", name),
        }
    }

    // A stage that reviews kernel code only has nothing to say about a diff
    // that touches none, unless it was asked for by name. Every stage gets
    // its kernel section only when the diff touches the kernel.
    let kernel = state_touches_kernel(state);
    if state.manual_stages.is_none() && !kernel {
        selected_defs.retain(|def| !KERNEL_ONLY_STAGES.contains(&def.name));
    }
    let selected_defs: Vec<&'static AnalysisStage> = selected_defs
        .into_iter()
        .map(|def| stage_for(def, kernel))
        .collect();

    let mut stages = Vec::new();
    if use_combined {
        if !selected_defs.is_empty() {
            let includes = selected_defs
                .iter()
                .flat_map(|def| instruction_files(def))
                .collect();
            stages.push(build_combined_analysis_stage_with_includes(
                selected_defs,
                includes,
                openbsd_system_prompt,
                STAGE_JSON_SCHEMA_EXAMPLE,
                false,
                validate_concerns_output,
                format_concerns_feedback,
                max_turns,
                temperature,
                resolve_combined_stage_effort(state),
            ));
        }
    } else {
        for def in selected_defs {
            let effort = resolve_stage_effort(state, def.name);
            stages.push(analysis_stage(def, max_turns, temperature, effort));
        }
    }
    if include_prior_feedback {
        let prior_effort = resolve_stage_effort(
            state,
            crate::workflows::prior_feedback::PRIOR_FEEDBACK_STAGE_NAME,
        );
        stages.extend(
            crate::workflows::prior_feedback::build_prior_feedback_stages(
                state,
                || openbsd_system_prompt(true),
                max_turns,
                temperature,
                prior_effort,
            ),
        );
    }
    stages
}

/// How a finding is named, with OpenBSD's naming rules for the title.
const PROBLEM_RULE: &str = r#""problem" (a short naming string. BUG NAME RULES: 1) less than 80 characters, 2) preferably start with a short subsystem prefix like 'uvm:', 'netinet:' or 'iwx:', 3) NEVER use backquotes, 4) if referring to a function, use fn_name() format, 5) try to describe the root cause instead of the consequence of the problem)"#;

/// The finding fields both verification stages emit after the name.
const FINDING_FIELDS: &str = r#""severity" ("Low", "Medium", "High", "Critical", or "Unknown"), "severity_explanation" (the reasoning and proof, never using backquotes), "preexisting" (boolean), and "locations" (an array of objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be "PARENT" for deleted/pre-patch code or "REVISION" for added/modified/context code)"#;

/// Shows one finding covering two clusters, since several concerns about one
/// defect at different sites are one finding.
const VERIFICATION_EXAMPLE: &str = r#"Example Output:
```json
{
  "findings": [
    {
      "source_ids": ["G1", "G3", "C1", "C2", "C4"],
      "problem": "food: opt leaked on each continue in parse_opts()",
      "severity": "Low",
      "severity_explanation": "1. parse_opts() allocates opt with strdup() at the top of the loop. 2. The continue on an unknown keyword and the continue on an empty value both skip the free(opt) at the end of the loop body. 3. Each such line in the configuration file leaks one string; the file is read once at startup.",
      "preexisting": false,
      "locations": [
        {
          "file": "usr.sbin/food/parse.c",
          "function_or_symbol": "parse_opts",
          "line": 212,
          "code_snippet": "continue;",
          "side": "REVISION",
          "why_this_location_matters": "Unknown keyword: skips free(opt)."
        },
        {
          "file": "usr.sbin/food/parse.c",
          "function_or_symbol": "parse_opts",
          "line": 231,
          "code_snippet": "continue;",
          "side": "REVISION",
          "why_this_location_matters": "Empty value: skips free(opt)."
        }
      ]
    }
  ],
  "inconclusive_concerns": [
    {
      "source_ids": ["G2"],
      "type": "Locking",
      "description": "foo_intr() may read sc_flags while foo_ioctl() updates it without the mutex",
      "estimated_severity": "Medium",
      "signal_reason": "mixed_signals",
      "concern_arguments": "foo_ioctl() now sets sc_flags after mtx_leave(&sc->sc_mtx).",
      "dismissal_arguments": "Dismissed on the assumption that the interrupt is disabled while the ioctl runs.",
      "verification_question": "Check whether foo_ioctl() disables the interrupt before it writes sc_flags, and whether foo_intr() reads sc_flags under sc_mtx.",
      "preexisting": false,
      "locations": [
        {
          "file": "sys/dev/pci/if_foo.c",
          "function_or_symbol": "foo_ioctl",
          "line": 640,
          "code_snippet": "sc->sc_flags |= FOO_F_UP;",
          "side": "REVISION",
          "why_this_location_matters": "The write is now outside sc_mtx."
        }
      ]
    }
  ],
  "dismissed_ids": ["G4"]
}
```"#;

/// OpenBSD inputs of the shared verification shard stage.
pub static OPENBSD_VERIFICATION_PROFILE:
    crate::workflows::verification_shards::VerificationShardProfile =
    crate::workflows::verification_shards::VerificationShardProfile {
        stage_name: "verification",
        instruction: STAGE_VERIFICATION_INSTRUCTION,
        instruction_files: &["stages/verification.md"],
        problem_rule: PROBLEM_RULE,
        example_output: VERIFICATION_EXAMPLE,
        wants_series_context: true,
        system_prompt: openbsd_system_prompt,
        stage_lookup: analysis_stage_by_name,
    };

pub fn verification_shard_stage_with_effort(
    stage_name: &'static str,
    shard_clusters: Vec<Value>,
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<OpenBsdPatchReviewState, VerificationOutput> {
    crate::workflows::verification_shards::verification_shard_stage(
        &OPENBSD_VERIFICATION_PROFILE,
        stage_name,
        shard_clusters,
        max_turns,
        temperature,
        effort,
    )
}

/// One verification shard per batch of deduplicated clusters.
pub fn resolve_verification_stages_with_options(
    state: &OpenBsdPatchReviewState,
    max_turns: usize,
    temperature: f32,
) -> Vec<Box<dyn ExecutableStage<OpenBsdPatchReviewState>>> {
    crate::workflows::verification_shards::resolve_verification_stages(
        &OPENBSD_VERIFICATION_PROFILE,
        state,
        max_turns,
        temperature,
    )
}

/// Verification as one stage over every concern and dismissal, without
/// deduplication. The workflow runs the sharded stages instead.
pub fn verification_stage(
    max_turns: usize,
    temperature: f32,
) -> Stage<OpenBsdPatchReviewState, VerificationOutput> {
    verification_stage_with_effort(max_turns, temperature, None)
}

pub fn verification_stage_with_effort(
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<OpenBsdPatchReviewState, VerificationOutput> {
    let series_context = series_context_placeholder(VERIFICATION.wants_series_context);
    let user_template = with_series_context(
        PromptTemplate::<OpenBsdPatchReviewState>::new(format!(
            r#"{STAGE_VERIFICATION_INSTRUCTION}

<false_positive_guide>
@include("false-positive-guide.md")
</false_positive_guide>

<severity_guidelines>
@include("severity.md")
</severity_guidelines>@includes

CRITICAL REVIEW DIRECTIVE: To dismiss a concern as a false positive, you must have concrete evidence in the code that proves the concern is invalid. Never drop a raised concern into 'dismissed_concerns' in this stage: every consolidated concern must be placed either in 'findings' (if well-justified with concrete code proof and no competing dismissal) or in 'inconclusive_concerns' (if contested, speculative, or requiring tool verification). Also inspect every standalone dismissed_concern: if it dismissed a plausible bug using an unverified assumption, promote it into 'inconclusive_concerns' with '"signal_reason": "speculative_dismissal"'.{series_context}

Aggregated Concerns:
{{{{aggregated_concerns}}}}

Aggregated Dismissed Concerns:
{{{{aggregated_dismissed_concerns}}}}

Return ONLY a JSON object with 'findings', 'inconclusive_concerns', and 'dismissed_concerns' arrays.
- LINEAGE REQUIREMENT ('source_ids'): Every input item in Aggregated Concerns has an "id" ("C1", "C2", ...) and every input item in Aggregated Dismissed Concerns has an "id" ("D1", "D2", ...). Every output object across 'findings', 'inconclusive_concerns', and 'dismissed_concerns' MUST include a non-empty "source_ids" array listing the exact input "id" string(s) merged into that item (e.g. ["C1", "D2"]). Every input "id" (all C* and D* IDs) MUST appear in at least one output item's "source_ids". Category 1a 'findings' may ONLY reference C* IDs (any contested C* + D* or promoted D* must go to 'inconclusive_concerns'), and Category 1b 'dismissed_concerns' may ONLY reference D* IDs (never C* IDs).
- Each object in 'findings' (Category 1a: well-justified concerns) MUST use the keys: "source_ids" (non-empty array of C* input IDs), {PROBLEM_RULE}, {FINDING_FIELDS}, and may include "stages" (array of stage names) and "prompts" (array of prompt files).
- Each object in 'inconclusive_concerns' (Category 2: Inconclusive) MUST use the keys: "source_ids" (non-empty array of input IDs), "type", "description", "estimated_severity" ("Low", "Medium", "High", "Critical", or "Unknown"), "signal_reason" ("mixed_signals", "speculative_concern", "speculative_dismissal", "series_interaction", or "other"), "concern_arguments" (consolidated arguments for why the bug can occur), "dismissal_arguments" (consolidated arguments and snippets from any competing or standalone dismissal, or "" if none), "verification_question" (the specific code question post-verification must answer with tools), "preexisting" (boolean), and "locations" (array of location objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be "PARENT" or "REVISION"), and may include "stages" and "prompts".
- Each object in 'dismissed_concerns' (Category 1b: well-justified dismissals) MUST use the keys: "source_ids" (non-empty array of D* input IDs), "type", "description", "reasoning", and "locations" (array of location objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be "PARENT" or "REVISION"), and may include "stages" and "prompts".
Do not invent line numbers; use null when exact values are unknown."#
        ))
        .include_file("stages/verification.md")
        .include_file("false-positive-guide.md")
        .include_file("severity.md")
        .include_files_from_state(|s: &OpenBsdPatchReviewState| {
            extra_prompt_paths_for_state(s, analysis_stage_by_name)
        }),
        VERIFICATION.wants_series_context,
    )
    .with_var("aggregated_concerns", |s: &OpenBsdPatchReviewState| {
        render_items_with_untrusted_prior_context(&s.all_concerns)
    })
    .with_var("aggregated_dismissed_concerns", |s: &OpenBsdPatchReviewState| {
        render_items_with_untrusted_prior_context(&s.all_dismissed_concerns)
    });

    Stage::builder(VERIFICATION.name)
        .system_prompt(openbsd_system_prompt(true))
        .user_prompt(user_template)
        .output_format(
            OutputFormat::json()
                .with_validator(validate_verification_stage_output)
                .with_feedback_formatter(format_verification_stage_feedback),
        )
        .policy(StagePolicy {
            tools: ToolScope::All,
            max_turns,
            temperature,
            reasoning_effort: effort.map(crate::ai::EffortMode::verification_stage_effort),
            ..Default::default()
        })
        .skip_if(|s| s.all_concerns.is_empty() && s.all_dismissed_concerns.is_empty())
        .reduce(|state, out: VerificationOutput| {
            apply_verification_stage_output(state, out, analysis_stage_by_name);
        })
        .build()
}

pub fn post_verification_stage(
    stage_name: &'static str,
    batch: Vec<Value>,
    max_turns: usize,
    temperature: f32,
) -> Stage<OpenBsdPatchReviewState, PostVerificationOutput> {
    post_verification_stage_with_effort(stage_name, batch, max_turns, temperature, None)
}

pub fn post_verification_stage_with_effort(
    stage_name: &'static str,
    batch: Vec<Value>,
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<OpenBsdPatchReviewState, PostVerificationOutput> {
    let candidate_json = render_items_with_untrusted_prior_context(&batch);
    let batch_for_prompts = batch.clone();
    let batch_for_validate = batch.clone();
    let batch_for_reduce = batch;
    let series_context = series_context_placeholder(POST_VERIFICATION.wants_series_context);
    let user_template = with_series_context(
        PromptTemplate::<OpenBsdPatchReviewState>::new(format!(
            r#"{STAGE_POST_VERIFICATION_INSTRUCTION}

<false_positive_guide>
@include("false-positive-guide.md")
</false_positive_guide>

<severity_guidelines>
@include("severity.md")
</severity_guidelines>@includes

CRITICAL REVIEW DIRECTIVE: To dismiss a candidate issue as a false positive, you must find concrete evidence in the code that proves the issue is invalid and quote that disproving code in `dismissed_concerns[].locations` (for a duplicate of a finding in `<validated_findings>` under the Scope and Duplicate Rule, carry forward the candidate's target location instead). If you cannot find concrete proof of safety and the candidate is no such duplicate, you must validate and report the finding in `findings`.{series_context}

Findings Already Validated by Verification (never report these again):
<validated_findings>
{{{{validated_findings}}}}
</validated_findings>

Inconclusive Concern(s) to Verify:
{{{{candidate_inconclusive_concerns}}}}

Return ONLY a JSON object with 'findings' and 'dismissed_concerns' arrays. Every candidate in this batch MUST be accounted for in either 'findings' (if validated) or 'dismissed_concerns' (if disproved by concrete code or dismissed as a duplicate of a finding in `<validated_findings>`); never return both arrays empty.
- LINEAGE REQUIREMENT ('source_ids'): Every inconclusive concern in this batch has an "id" ("I1", "I2", ...). Every object in 'findings' and 'dismissed_concerns' MUST include a non-empty "source_ids" array listing the exact candidate "I*" ID(s) from this batch that it resolves, and every candidate "I*" ID in this batch MUST be accounted for in at least one output item's "source_ids".
- Each object in 'findings' MUST use: "source_ids" (non-empty array of batch "I*" IDs), {PROBLEM_RULE}, {FINDING_FIELDS}.
- Each object in 'dismissed_concerns' MUST use: "source_ids" (non-empty array of batch "I*" IDs), "description" (the candidate issue that was disproved), "reasoning" (step-by-step explanation of how the inspected code disproves the candidate), and "locations" (a non-empty array of objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be "PARENT" or "REVISION", quoting the verbatim disproving code).
Do not invent line numbers; use null when exact values are unknown."#
        ))
        .include_file("stages/post-verification.md")
        .include_file("false-positive-guide.md")
        .include_file("severity.md")
        .include_files_from_state(move |s: &OpenBsdPatchReviewState| {
            extra_prompt_paths_for_items(
                &s.selected_guides,
                &batch_for_prompts,
                analysis_stage_by_name,
            )
        }),
        POST_VERIFICATION.wants_series_context,
    )
    .with_var(
        "candidate_inconclusive_concerns",
        move |_: &OpenBsdPatchReviewState| candidate_json.clone(),
    )
    .with_var("validated_findings", render_validated_findings);

    Stage::builder(stage_name)
        .system_prompt(openbsd_system_prompt(true))
        .user_prompt(user_template)
        .output_format(
            OutputFormat::json()
                .with_validator(
                    move |out: &PostVerificationOutput, _: &OpenBsdPatchReviewState| {
                        validate_post_verification_batch_items(out, &batch_for_validate)
                    },
                )
                .with_feedback_formatter(format_post_verification_feedback),
        )
        .policy(StagePolicy {
            tools: ToolScope::All,
            max_turns,
            temperature,
            reasoning_effort: effort.map(crate::ai::EffortMode::verification_stage_effort),
            ..Default::default()
        })
        .reduce(move |state, out: PostVerificationOutput| {
            apply_post_verification_stage_output(
                state,
                stage_name,
                &batch_for_reduce,
                out,
                analysis_stage_by_name,
            );
        })
        .build()
}

/// One post-verification stage per batch of inconclusive concerns, batched by
/// severity and named `post-verification-1` onwards. No inconclusive
/// concerns, no stages.
pub fn resolve_post_verification_stages_with_options(
    state: &OpenBsdPatchReviewState,
    max_turns: usize,
    temperature: f32,
) -> Vec<Box<dyn ExecutableStage<OpenBsdPatchReviewState>>> {
    let effort = state.effort;
    batch_inconclusive_concerns_by_severity(&state.inconclusive_concerns)
        .into_iter()
        .enumerate()
        .map(|(idx, batch)| {
            Box::new(post_verification_stage_with_effort(
                POST_VERIFICATION_STAGE_NAMES[idx],
                batch,
                max_turns,
                temperature,
                effort,
            )) as Box<dyn ExecutableStage<OpenBsdPatchReviewState>>
        })
        .collect()
}

pub fn report_stage(max_turns: usize, temperature: f32) -> Stage<OpenBsdPatchReviewState, String> {
    report_stage_with_effort(max_turns, temperature, None)
}

pub fn report_stage_with_effort(
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<OpenBsdPatchReviewState, String> {
    Stage::builder(REPORT.name)
        .system_prompt(openbsd_system_prompt(true))
        .user_prompt(
            PromptTemplate::<OpenBsdPatchReviewState>::new(format!(
                r#"{STAGE_REPORT_INSTRUCTION}

Findings:
{{{{findings}}}}

Return raw text output, not JSON."#
            ))
            .include_file("stages/report.md")
            .include_file("inline-template.md")
            .with_var("findings", |s: &OpenBsdPatchReviewState| {
                crate::workflows::prior_attribution::report_findings_json(&s.findings)
            }),
        )
        .output_format(OutputFormat::text_with_validator(
            validate_inline_format,
            format_inline_feedback,
        ))
        .policy(StagePolicy {
            tools: ToolScope::All,
            max_turns,
            temperature,
            reasoning_effort: effort.map(crate::ai::EffortMode::report_stage_effort),
            recitation_policy: RecitationPolicy::FallbackToFreeForm {
                reminder: "CRITICAL OVERRIDE: Your previous response was blocked by the API recitation filter for quoting large blocks of the patch diff verbatim. Do NOT quote full diff hunks or multi-line code blocks. Instead, start with the Commit/Author/Subject headers, write the summary, and for each finding include only a single short '> ' context line (1-2 lines maximum) to anchor the location before describing the issue in plain prose.".to_string(),
            },
            ..Default::default()
        })
        .skip_if(|s| s.skip_report)
        .reduce(|state, out: String| {
            state.review_inline = out;
        })
        .build()
}

// ---------------------------------------------------------------------------
// Complete OpenBSD Review Workflow Graph
// ---------------------------------------------------------------------------

/// Constructs the complete declarative workflow for OpenBSD kernel patch review.
pub fn build_openbsd_patch_review_workflow() -> Workflow<OpenBsdPatchReviewState> {
    build_openbsd_patch_review_workflow_with_options(20, 0.0)
}

/// Constructs the declarative workflow with custom per-stage interaction limits and temperature.
pub fn build_openbsd_patch_review_workflow_with_options(
    max_turns: usize,
    temperature: f32,
) -> Workflow<OpenBsdPatchReviewState> {
    build_openbsd_patch_review_workflow_with_effort(max_turns, temperature, None)
}

/// Constructs the declarative workflow with the reasoning effort the review
/// was configured for, on models that support it.
pub fn build_openbsd_patch_review_workflow_with_effort(
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Workflow<OpenBsdPatchReviewState> {
    Workflow::builder("openbsd_patch_review")
        .dynamic_parallel(
            planning_stage_with_effort(temperature, effort),
            move |state| resolve_analysis_stages_with_options(state, max_turns, temperature),
            ParallelPolicy::BestEffort,
        )
        .early_exit_if(
            |s| s.all_concerns.is_empty() && s.all_dismissed_concerns.is_empty(),
            "No concerns or dismissed concerns raised in initial analysis stages",
        )
        // Verification shards are the only path from a candidate cluster to
        // a finding, so a failed shard aborts the review instead of silently
        // dropping its clusters.
        .dynamic_parallel(
            deduplication_stage_with_effort(temperature, effort),
            move |state| resolve_verification_stages_with_options(state, max_turns, temperature),
            ParallelPolicy::FailFast,
        )
        .resolved_parallel(
            move |state| {
                resolve_post_verification_stages_with_options(state, max_turns, temperature)
            },
            ParallelPolicy::BestEffort,
        )
        .early_exit_if(
            |s| s.findings.is_empty(),
            "No findings validated in verification stages",
        )
        .resolved_parallel(
            move |state| {
                crate::workflows::prior_attribution::resolve_prior_attribution_stages(
                    state,
                    temperature,
                )
            },
            ParallelPolicy::FailFast,
        )
        .stage(report_stage_with_effort(max_turns, temperature, effort))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The verification example is valid JSON and shows one finding covering
    /// several clusters, which is what it is there to teach.
    #[test]
    fn test_verification_example_merges_clusters() {
        let json = VERIFICATION_EXAMPLE
            .split("```json")
            .nth(1)
            .and_then(|rest| rest.split("```").next())
            .expect("example has a fenced JSON block");
        let example: Value = serde_json::from_str(json).expect("example is valid JSON");
        let clusters: Vec<&str> = example["findings"][0]["source_ids"]
            .as_array()
            .expect("finding has source_ids")
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| id.starts_with('G'))
            .collect();
        assert!(clusters.len() >= 2, "example finding covers {clusters:?}");
        assert_eq!(
            OPENBSD_VERIFICATION_PROFILE.example_output,
            VERIFICATION_EXAMPLE
        );
    }

    /// A concerns answer is checked field by field, and a dismissal needs
    /// the code that disproves it.
    #[test]
    fn test_validate_concerns_output_enforces_required_fields() {
        let state = OpenBsdPatchReviewState::default();
        let missing_type = StageConcernsOutput {
            concerns: vec![json!({
                "description": "mbuf leaked on the error path",
                "reasoning": "m_pullup failure returns without m_freem",
                "preexisting": false,
                "locations": []
            })],
            dismissed_concerns: vec![],
        };
        assert!(validate_concerns_output(&missing_type, &state).is_err());

        let proof = json!({
            "file": "sys/net/if_ethersubr.c",
            "function_or_symbol": "ether_input",
            "line": 400,
            "code_snippet": "if (m == NULL) return;",
            "side": "REVISION",
            "why_this_location_matters": "m_pullup freed the chain already"
        });
        let valid = StageConcernsOutput {
            concerns: vec![json!({
                "type": "Memory Leak",
                "description": "mbuf leaked on the error path",
                "reasoning": "m_pullup failure returns without m_freem",
                "preexisting": false,
                "locations": []
            })],
            dismissed_concerns: vec![json!({
                "type": "Resource Management",
                "description": "Double free of the chain",
                "reasoning": "m_pullup frees the chain on failure",
                "locations": [proof]
            })],
        };
        assert!(validate_concerns_output(&valid, &state).is_ok());

        let unproven_dismissal = StageConcernsOutput {
            concerns: vec![],
            dismissed_concerns: vec![json!({
                "type": "Resource Management",
                "description": "Double free of the chain",
                "reasoning": "m_pullup frees the chain on failure",
                "locations": []
            })],
        };
        let err = validate_concerns_output(&unproven_dismissal, &state)
            .expect_err("a dismissal without proof must fail validation");
        assert!(err.contains("dismissed_concerns[0]"), "{err}");
    }

    /// Each stage's instruction names that stage's own frame, and in its
    /// kernel form its own kernel section, and nothing else.
    ///
    /// A directive naming the wrong file still renders, and renders something
    /// plausible -- another stage's instruction -- so a transposed name would
    /// survive every test that only checks the prompt is non-empty. The
    /// pairing is asserted rather than assumed.
    #[test]
    fn test_each_stage_instruction_names_its_own_file() {
        for (table, sections) in [
            (ANALYSIS_STAGES, &["", ".kernel"][..]),
            (GENERIC_ANALYSIS_STAGES, &[""][..]),
        ] {
            assert_eq!(table.len(), ANALYSIS_STAGES.len());
            for stage in table {
                let expected: Vec<String> = sections
                    .iter()
                    .map(|section| format!("stages/{}{section}.md", stage.name))
                    .collect();
                assert_eq!(
                    instruction_files(stage),
                    expected,
                    "analysis stage {} includes the wrong files",
                    stage.name
                );
            }
        }
        for (stage, instruction) in [
            (&VERIFICATION, STAGE_VERIFICATION_INSTRUCTION),
            (&POST_VERIFICATION, STAGE_POST_VERIFICATION_INSTRUCTION),
            (&REPORT, STAGE_REPORT_INSTRUCTION),
        ] {
            assert_eq!(
                instruction,
                format!(r#"@include("stages/{}.md")"#, stage.name),
                "consolidation stage {} includes the wrong file",
                stage.name
            );
        }
    }

    fn diff_of(paths: &[&str]) -> String {
        paths
            .iter()
            .map(|p| format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-a\n+b\n"))
            .collect()
    }

    #[test]
    fn test_kernel_is_everything_under_sys() {
        assert!(touches_kernel(&diff_of(&["sys/net/if.c"])));
        assert!(!touches_kernel(&diff_of(&["usr.sbin/vmctl/vmctl.c"])));
        assert!(touches_kernel(&diff_of(&[
            "sys/kern/kern_pledge.c",
            "lib/libc/sys/pledge.2"
        ])));
        // A sysctl/ or system/ directory is not the kernel.
        assert!(!touches_kernel(&diff_of(&["sbin/sysctl/sysctl.c"])));
        assert!(touches_kernel(""));
    }

    /// The kernel guides travel with the kernel sections: a review of a diff
    /// that touches no kernel file gets neither, and the kernel form loses
    /// none.
    #[test]
    fn test_kernel_guides_only_reach_kernel_reviews() {
        for def in ANALYSIS_STAGES {
            assert_eq!(stage_for(def, true).instruction, def.instruction);
            assert_eq!(stage_for(def, true).guides, def.guides);
            assert!(stage_for(def, false).guides.is_empty(), "{}", def.name);
        }
    }

    fn stage_names(state: &OpenBsdPatchReviewState) -> Vec<&'static str> {
        resolve_analysis_stages_with_options(state, 1, 0.0)
            .iter()
            .map(|stage| stage.name())
            .filter(|name| analysis_stage_by_name(name).is_some())
            .collect()
    }

    /// A diff made inside sys/ names net/if.c in the mail. The applied
    /// commit names sys/net/if.c, and that is what decides.
    #[test]
    fn test_the_applied_commit_decides_whether_a_diff_touches_the_kernel() {
        let state = OpenBsdPatchReviewState {
            target_commit_diff: diff_of(&["sys/net/if.c"]),
            target_commit_diff_only: diff_of(&["net/if.c"]),
            ..Default::default()
        };
        assert!(state_touches_kernel(&state));
    }

    #[test]
    fn test_kernel_only_stages_skip_userland_diffs() {
        let mut state = OpenBsdPatchReviewState {
            target_commit_diff: diff_of(&["usr.sbin/vmctl/vmctl.c"]),
            ..Default::default()
        };
        for stage in KERNEL_ONLY_STAGES {
            assert!(!stage_names(&state).contains(stage), "{stage}");
        }
        assert!(stage_names(&state).contains(&"locking"));

        // Asked for by name, it runs anyway.
        state.manual_stages = Some(vec!["hardware".to_string()]);
        assert_eq!(stage_names(&state), ["hardware"]);

        state.manual_stages = None;
        for paths in [
            &["sys/dev/pci/if_em.c"][..],
            &["sys/dev/pci/if_em.c", "usr.sbin/vmctl/vmctl.c"],
        ] {
            state.target_commit_diff = diff_of(paths);
            for stage in KERNEL_ONLY_STAGES {
                assert!(stage_names(&state).contains(stage), "{stage} {paths:?}");
            }
        }
    }

    /// A stage prompt carries the frame, and the kernel section and guides
    /// only when the diff touches the kernel.
    #[tokio::test]
    async fn test_stage_prompt_carries_the_kernel_section_for_kernel_diffs() {
        let base = tempfile::tempdir().unwrap();
        let stages = base.path().join("stages");
        std::fs::create_dir_all(&stages).unwrap();
        std::fs::write(stages.join("locking.md"), "FRAME-TEXT").unwrap();
        std::fs::write(stages.join("locking.kernel.md"), "KERNEL-TEXT").unwrap();
        std::fs::write(base.path().join("locking.md"), "KERNEL-GUIDE").unwrap();

        let locking = analysis_stage_by_name("locking").unwrap();
        for (paths, kernel) in [
            (&["sys/net/if.c"][..], true),
            (&["usr.bin/tmux/tmux.c"][..], false),
            (&["sys/net/if.c", "usr.bin/tmux/tmux.c"][..], true),
        ] {
            let state = OpenBsdPatchReviewState {
                target_commit_diff: diff_of(paths),
                ..Default::default()
            };
            let def = stage_for(locking, state_touches_kernel(&state));
            let rendered = analysis_user_prompt(def)
                .render_for_model(&state, base.path())
                .await
                .unwrap();
            assert!(!rendered.contains("@include("), "{rendered}");
            assert!(rendered.contains("FRAME-TEXT"), "{paths:?}");
            assert_eq!(rendered.contains("KERNEL-TEXT"), kernel, "{paths:?}");
            assert_eq!(rendered.contains("KERNEL-GUIDE"), kernel, "{paths:?}");
        }

        // A kernel section that does not exist renders as nothing.
        std::fs::remove_file(stages.join("locking.kernel.md")).unwrap();
        let state = OpenBsdPatchReviewState {
            target_commit_diff: diff_of(&["sys/net/if.c"]),
            ..Default::default()
        };
        let rendered = analysis_user_prompt(stage_for(locking, true))
            .render_for_model(&state, base.path())
            .await
            .unwrap();
        assert!(!rendered.contains("@include("), "{rendered}");
        assert!(rendered.contains("FRAME-TEXT"));
    }

    #[tokio::test]
    async fn test_system_prompt_carries_the_kernel_core_for_kernel_diffs() {
        let base = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("review-core.md"), "CORE").unwrap();
        std::fs::write(base.path().join("review-core.kernel.md"), "KERNEL-CORE").unwrap();
        for (paths, kernel) in [
            (&["sys/net/if.c"][..], true),
            (&["bin/ksh/eval.c"][..], false),
            (&["sys/net/if.c", "bin/ksh/eval.c"][..], true),
        ] {
            let state = OpenBsdPatchReviewState {
                target_commit_diff: diff_of(paths),
                ..Default::default()
            };
            let rendered = openbsd_system_prompt(true)
                .render_for_model(&state, base.path())
                .await
                .unwrap();
            assert!(rendered.contains("CORE"));
            assert_eq!(rendered.contains("KERNEL-CORE"), kernel, "{paths:?}");
        }
    }

    /// Every `@include` the system prompt writes must be registered with
    /// `include_file()`.
    ///
    /// The renderer only substitutes directives it was told about: it walks the
    /// registered inclusions and replaces each one's directive text. A
    /// directive the template writes but never registers is therefore not an
    /// error and not empty -- it survives verbatim, and the model is handed the
    /// string `@include("review-core.md")` where the reviewer persona should be.
    #[tokio::test]
    async fn test_system_prompt_resolves_every_directive() {
        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/openbsd/prompts");
        let rendered = openbsd_system_prompt(true)
            .render_for_model(&OpenBsdPatchReviewState::default(), &base)
            .await
            .expect("system prompt renders");
        assert!(
            !rendered.contains("@include("),
            "unresolved include directive in rendered system prompt:\n{rendered}"
        );
        assert!(
            rendered.contains("expert OpenBSD"),
            "review-core.md did not reach the prompt: a missing file renders empty, \
             which the directive check above cannot tell from a resolved one"
        );
        assert_eq!(
            rendered.matches("TOOL USAGE").count(),
            1,
            "tool-usage guidance is stated twice: it belongs to the harness and \
             lives in this template, so a prompt set must not restate it"
        );
    }

    /// The verification validators refuse an item without `source_ids` and an
    /// input ID nobody accounts for, so a prompt that never asks for them has
    /// every review rejected until the retry feedback names the field. The
    /// requirement has to reach the model, in each collection it applies to.
    #[tokio::test]
    async fn test_verification_prompts_ask_for_source_ids() {
        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/openbsd/prompts");
        let state = OpenBsdPatchReviewState::default();

        // The shard the workflow runs carries the OpenBSD instruction, not a
        // directive left unresolved in its place.
        let shard = verification_shard_stage_with_effort(
            VERIFICATION_STAGE_NAMES[0],
            Vec::new(),
            20,
            0.0,
            None,
        )
        .user_prompt
        .render_for_model(&state, &base)
        .await
        .expect("verification shard prompt renders");
        assert!(!shard.contains("@include("), "{shard}");
        assert!(
            shard.contains("# Verification and severity estimation"),
            "{shard}"
        );
        assert!(shard.contains("LINEAGE REQUIREMENT"), "{shard}");
        for collection in ["'findings'", "'inconclusive_concerns'"] {
            let line = shard
                .lines()
                .find(|l| l.starts_with(&format!("- Each object in {collection}")))
                .unwrap_or_else(|| panic!("no key list for {collection}"));
            assert!(line.contains("\"source_ids\""), "{line}");
        }

        let verification = verification_stage(20, 0.0)
            .user_prompt
            .render_for_model(&state, &base)
            .await
            .expect("verification prompt renders");
        assert!(
            verification.contains("LINEAGE REQUIREMENT"),
            "{verification}"
        );
        for collection in [
            "'findings'",
            "'inconclusive_concerns'",
            "'dismissed_concerns'",
        ] {
            let line = verification
                .lines()
                .find(|l| l.starts_with(&format!("- Each object in {collection}")))
                .unwrap_or_else(|| panic!("no key list for {collection}"));
            assert!(line.contains("\"source_ids\""), "{line}");
        }

        let post = post_verification_stage(POST_VERIFICATION_STAGE_NAMES[0], Vec::new(), 20, 0.0)
            .user_prompt
            .render_for_model(&state, &base)
            .await
            .expect("post-verification prompt renders");
        assert!(post.contains("LINEAGE REQUIREMENT"), "{post}");
        for collection in ["'findings'", "'dismissed_concerns'"] {
            let line = post
                .lines()
                .find(|l| l.starts_with(&format!("- Each object in {collection}")))
                .unwrap_or_else(|| panic!("no key list for {collection}"));
            assert!(line.contains("\"source_ids\""), "{line}");
        }
    }

    #[test]
    fn post_verification_prompt_lists_findings_validated_by_verification() {
        let stage = post_verification_stage(
            POST_VERIFICATION_STAGE_NAMES[0],
            vec![json!({"id": "I1", "description": "candidate"})],
            1,
            0.0,
        );
        let empty = stage
            .user_prompt
            .render_for_log(&OpenBsdPatchReviewState::default());
        assert!(empty.contains("<validated_findings>\n(none)\n</validated_findings>"));

        let state = OpenBsdPatchReviewState {
            verification_findings: vec![json!({
                "id": "VF1",
                "severity": "High",
                "preexisting": true,
                "problem": "em: mbuf leaked on the error path",
                "locations": [{"file": "sys/dev/pci/if_em.c", "function_or_symbol": "em_encap"}]
            })],
            ..Default::default()
        };
        let rendered = stage.user_prompt.render_for_log(&state);
        assert!(rendered.contains(
            "- VF1 [High, pre-existing] em: mbuf leaked on the error path (at sys/dev/pci/if_em.c:em_encap)"
        ));
    }

    #[test]
    fn test_build_openbsd_patch_review_workflow() {
        let workflow = build_openbsd_patch_review_workflow();
        assert_eq!(workflow.name, "openbsd_patch_review");
    }

    /// The name a stage registers under is the name the tables recognise and
    /// label. A stage the progress display cannot label is counted but never
    /// shown, so the lookup is checked for every entry rather than a sample.
    #[test]
    fn test_stage_names_are_resolvable_and_labelled() {
        for stage in ANALYSIS_STAGES {
            assert!(
                analysis_stage_by_name(stage.name).is_some(),
                "analysis stage {} does not resolve",
                stage.name
            );
            assert_eq!(stage_short_label(stage.name), Some(stage.short));
        }
        for stage in CONSOLIDATION_STAGES {
            assert!(
                consolidation_stage_by_name(stage.name).is_some(),
                "consolidation stage {} does not resolve",
                stage.name
            );
            assert_eq!(stage_short_label(stage.name), Some(stage.short));
        }
    }

    #[test]
    fn test_planning_stage_with_effort_parses_and_clamps_stage_efforts() {
        let stage = planning_stage_with_effort(0.0, Some(crate::ai::EffortMode::Dynamic));
        assert_eq!(
            stage.policy.reasoning_effort,
            Some(crate::ai::ReasoningEffort::Low)
        );
        if let OutputFormat::Json {
            schema: Some(ref s),
            ..
        } = stage.output_format
        {
            assert!(s["properties"]["stage_efforts"].is_object());
        } else {
            panic!("expected planning_stage_with_effort(Some(Dynamic)) to use json_with_schema");
        }

        let mut state = OpenBsdPatchReviewState {
            effort: Some(crate::ai::EffortMode::Dynamic),
            ..Default::default()
        };
        for (body, valid) in [
            (r#"{"relevant_stages": []}"#, false),
            (
                r#"{"relevant_stages": [], "stage_efforts": {"goal": "medium"}}"#,
                true,
            ),
            (
                r#"{"relevant_stages": [], "stage_efforts": {"unknown_stage": "medium"}}"#,
                false,
            ),
            (
                r#"{"relevant_stages": [], "stage_efforts": {"goal": "invalid_effort"}}"#,
                false,
            ),
        ] {
            assert_eq!(
                stage.output_format.validate(body, &state).is_ok(),
                valid,
                "{body}"
            );
        }

        let output = PlanningOutput {
            relevant_stages: vec!["resources".to_string()],
            stage_efforts: [
                ("goal".to_string(), "medium".to_string()),
                ("implementation".to_string(), "high".to_string()),
                ("execution_flow".to_string(), "low".to_string()),
                ("stage_resources".to_string(), "HIGH".to_string()),
                ("unknown_stage".to_string(), "medium".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        (stage.reducer)(&mut state, output);

        assert_eq!(
            state.planned_stages,
            ["goal", "implementation", "execution-flow", "resources"]
        );
        for (name, effort) in [
            ("goal", crate::ai::ReasoningEffort::Medium),
            ("implementation", crate::ai::ReasoningEffort::High),
            // "low" is clamped up to Medium for analysis stages.
            ("execution-flow", crate::ai::ReasoningEffort::Medium),
            ("resources", crate::ai::ReasoningEffort::High),
            // A stage the planner left out defaults to High.
            ("locking", crate::ai::ReasoningEffort::High),
        ] {
            assert_eq!(resolve_stage_effort(&state, name), Some(effort), "{name}");
        }
    }

    /// Every stage outside the planner's choice takes its effort from the
    /// configured mode, and none at all when no mode is configured.
    #[test]
    fn test_fixed_stages_take_their_effort_from_the_mode() {
        use crate::ai::EffortMode;
        for mode in [
            None,
            Some(EffortMode::Low),
            Some(EffortMode::Mid),
            Some(EffortMode::High),
            Some(EffortMode::Dynamic),
        ] {
            let light = mode.map(EffortMode::lightweight_stage_effort);
            let verify = mode.map(EffortMode::verification_stage_effort);
            let report = mode.map(EffortMode::report_stage_effort);
            assert_eq!(
                planning_stage_with_effort(0.0, mode)
                    .policy
                    .reasoning_effort,
                light
            );
            assert_eq!(
                report_stage_with_effort(20, 0.0, mode)
                    .policy
                    .reasoning_effort,
                report
            );
            assert_eq!(
                verification_stage_with_effort(20, 0.0, mode)
                    .policy
                    .reasoning_effort,
                verify
            );
            assert_eq!(
                post_verification_stage_with_effort(
                    POST_VERIFICATION_STAGE_NAMES[0],
                    Vec::new(),
                    20,
                    0.0,
                    mode
                )
                .policy
                .reasoning_effort,
                verify
            );
        }
    }

    /// Cheap mode skips planning and folds the selected stages into one
    /// combined stage. Each OpenBSD stage instruction is an `@include(...)` of
    /// its stage file, so the combined prompt must carry the files' text, not
    /// the directives.
    #[tokio::test]
    async fn test_cheap_mode_runs_one_combined_stage_with_the_stage_files() {
        struct CleanProvider {
            prompts: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl crate::ai::AiProvider for CleanProvider {
            async fn generate_content(
                &self,
                request: crate::ai::AiRequest,
            ) -> anyhow::Result<crate::ai::AiResponse> {
                self.prompts.lock().unwrap().push(
                    request
                        .messages
                        .iter()
                        .filter_map(|m| m.content.as_deref())
                        .collect(),
                );
                Ok(crate::ai::AiResponse {
                    content: Some(r#"{"concerns": [], "dismissed_concerns": []}"#.to_string()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    usage: None,
                    truncated: false,
                    served_from_cache: false,
                })
            }

            fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
                crate::ai::ProviderCapabilities {
                    model_name: "mock".to_string(),
                    context_window_size: 1000,
                }
            }
        }

        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/openbsd/prompts");
        let temp_dir = tempfile::tempdir().unwrap();
        let provider = std::sync::Arc::new(CleanProvider {
            prompts: std::sync::Mutex::new(Vec::new()),
        });
        let env = crate::workflow::stage::WorkflowEnv {
            provider: provider.clone(),
            tools: std::sync::Arc::new(crate::toolbox::ToolBox::new(temp_dir.path().to_path_buf())),
            base_dir: &base,
            context_tag: None,
        };
        let wf = build_openbsd_patch_review_workflow_with_options(1, 0.0);

        for manual in [None, Some(vec!["goal".to_string(), "locking".to_string()])] {
            provider.prompts.lock().unwrap().clear();
            let mut state = OpenBsdPatchReviewState {
                cheap_mode: true,
                manual_stages: manual.clone(),
                ..Default::default()
            };
            crate::workflow::WorkflowEngine::execute(&wf, &env, &mut state, None)
                .await
                .unwrap();
            let prompts = provider.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1, "cheap mode must skip planning");
            let prompt = &prompts[0];
            assert!(
                !prompt.contains("@include("),
                "unresolved include directive in the combined prompt:\n{prompt}"
            );
            for def in ANALYSIS_STAGES {
                let selected = manual
                    .as_ref()
                    .is_none_or(|stages| stages.iter().any(|s| s == def.name));
                let file =
                    std::fs::read_to_string(base.join(format!("stages/{}.md", def.name))).unwrap();
                let heading = file.lines().next().unwrap();
                assert_eq!(
                    prompt.contains(&format!("<analysis_domain name=\"{}\"", def.name)),
                    selected,
                    "{}",
                    def.name
                );
                assert_eq!(prompt.contains(heading), selected, "{heading}");
            }
        }
        assert_eq!(
            stage_short_label("analysis"),
            Some(COMBINED_ANALYSIS_SHORT_LABEL)
        );
        assert_eq!(
            crate::workflows::planned_stages_from(
                crate::project::ProjectId::OpenBsd,
                &["analysis"]
            ),
            crate::workflows::planned_stages_from(crate::project::ProjectId::OpenBsd, &["goal"])
                .into_iter()
                .map(|s| if s == "goal" {
                    "analysis".to_string()
                } else {
                    s
                })
                .collect::<Vec<_>>()
        );
    }
}
