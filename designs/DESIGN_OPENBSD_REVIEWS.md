# Design: OpenBSD Kernel Review Support

## Context

Reviewing OpenBSD changes needs its own prompt set and its own review workflow.
The tree has Kernel Normal Form (style(9)); its own kernel APIs (`pool_get`,
`rwlock`/`mutex`/`spl`, `tsleep`, `timeout_add`/`task_add`, `refcnt`,
`bus_dmamap_sync`, the byte-order helpers, the queue(3) macros); a single source
tree with no MAINTAINERS file; and a review etiquette of plain-text replies to
the tech@ mailing list. None of that survives translation from a Linux review.

The reviewed codebase is an explicit dimension, `ProjectId`. OpenBSD is one of
its values, alongside Linux, Sashiko, GCC and QEMU, and supplies its own workflow module,
prompt set and output validators.

## Design Decisions

- **A project, not a prompt override.** OpenBSD is `ProjectId::OpenBsd` with its
  own workflow module. What distinguishes a project is more than prompt text:
  the stage table, the report format and the output validators all differ, and a
  module is what can carry them. A directory override would leave those in the
  Linux workflow, where OpenBSD cannot change them without changing Linux too.
- **File-backed stage instructions.** The stage instructions, the reviewer
  identity and the per-stage guides are files under the prompt set, reached by
  `@include`. They are the part that gets iterated on, and editing a Markdown
  file to retune a review beats editing a string constant.
- **What describes the harness stays in Rust.** The turn budget and the
  paging of truncated tool output are properties of this program, not of a
  project. They live in the workflow's system prompt template. A prompt set
  that restated them would drift the first time the protocol changed.
- **No MAINTAINERS.** `ProjectId::OpenBsd::uses_maintainers()` is false. OpenBSD
  has no MAINTAINERS file, so no index is built and nothing downstream of one --
  subsystem attribution, maintainer-derived access -- applies. Access comes from
  the `[server.acl]` lists.
- **Source-tree location stays in config.** The OpenBSD source tree is selected
  via `git.repository_path` in the settings file, or
  `SASHIKO__GIT__REPOSITORY_PATH`.

## Architecture

### Project selection

`ProjectId::OpenBsd` reports `as_str() == "openbsd"` and
`prompt_dir() == "openbsd"`. Three places name the project, and they must agree:

- `--project openbsd` on the command line. The variant is pinned with
  `#[value(name = "openbsd")]`; clap would otherwise spell it `open-bsd` while
  serde and `FromStr` both read `openbsd`.
- `[project] kind = "openbsd"` in the settings file, checked against the
  selected project. A configuration naming one project and used for another is
  pointing at the wrong database.
- The database, stamped on first open by `ensure_project_stamp`. A mismatch is
  fatal: one project per instance, per database, per port.

The daemon spawns each review worker with `--project` and no `--prompts`, into a
cleared environment. The project selector therefore decides which prompt set a
review loads. `--prompts` remains available to point a single run at a directory
on disk.

`ProjectId::mailing_lists_path()` names `projects/openbsd/mailing_lists.toml`.
It tracks nothing and mutes all outbound mail: which lists are ingested is
left to `[mailing_lists] track` in the settings file, and no review is mailed
to tech@ by policy. The file is read at runtime, relative to the daemon's
working directory, and a missing file silently yields the built-in defaults,
which do not mute; a unit test parses the shipped file so that it stays
loadable.

### The prompt bundle

`build.rs` bundles every `projects/<project>/prompts/` directory under the
namespace `PROJECT_PROMPT_NAMESPACES` maps it to, which for OpenBSD is
`openbsd/`, and fingerprints the bundled files as its revision. Two directories
providing the same bundle path is a build error. At runtime the bundle is
installed under the XDG data directory, keyed by revision, and
`prompt_bundle::project_prompts_path(project)` resolves a project's directory
within it.

The OpenBSD set lives at `projects/openbsd/prompts/`, a sibling of the other
projects' sets.

### OpenBSD prompt set

```text
projects/openbsd/prompts/
├── review-core.md              # reviewer persona: OpenBSD, single tree, man pages
├── review-core.kernel.md       # KNF and kernel APIs               (kernel diffs)
├── callstack.md                # tracing OpenBSD call paths      (execution-flow)
├── technical-patterns.md       # OpenBSD anti-patterns           (execution-flow)
├── false-positive-guide.md     # common false positives  (verification, post-verification)
├── severity.md                 # severity rubric         (verification, post-verification)
├── inline-template.md          # tech@ reply format              (report)
├── locking.md                  # spl, mutex, rwlock, kernel locks (locking)
├── stages/
│   ├── goal.md, implementation.md, execution-flow.md, hardware.md,
│   │   performance.md, verification.md, post-verification.md, report.md
│   └── resources.md, locking.md, security.md,  # frames, and their
│       resources.kernel.md, locking.kernel.md,  # kernel sections
│       security.kernel.md                       # (kernel diffs)
└── maintainers/                # per-subsystem notes, selected by path and symbol
```

The file names follow the Linux prompt set, so the shared helpers that
recognise a prompt by name -- `extra_prompt_paths_for_items` leaves out
`review-core.md`, `false-positive-guide.md` and `severity.md` because every
stage that needs them attaches them already -- treat this set the same way.

Stage files are named for the stage they serve, which the stage table already
names, so the table derives the paths from the stage name rather than
restating the list.

### Kernel and userland

A diff touches the kernel when one of its files lies under `sys/`. Each
analysis stage is a frame, `stages/<stage>.md`, that holds for any code in the
tree, and may have a kernel section, `stages/<stage>.kernel.md`. The guides a
stage attaches are kernel guides and travel with the kernel section. A review
whose diff touches the kernel gets the frame, the kernel section and the
guides; any other review gets the frame alone, so a userland diff is not
reviewed against spl levels and SMR. `review-core.md` has a kernel section the
same way, `review-core.kernel.md`, which the system prompt carries with the
guidelines. A section that does not exist renders as nothing.

Userland is no single thing -- C programs and daemons, Perl tools, imported
code under `gnu/`, install media under `distrib/`, tests under `regress/` --
so it has no section of its own. What is specific to a part of it lives in the
maintainer notes for its paths.

The stage table exists in two forms, kernel and generic, each naming its own
files in its instructions, and the stage resolver hands out the form that fits
the diff, to single stages and the combined stage alike. The choice is made
when the stages are built rather than when a prompt renders, because the
renderer resolves only the directives it was given files for and the combined
stage writes each instruction into its own domain block. `hardware` and
`performance` review kernel code only and are left out of a review whose diff
touches no kernel file, unless they are asked for by name.

### `openbsd_patch_review`

The module owns its stage tables, its system prompt and its output validators.
It shares the execution state -- `OpenBsdPatchReviewState` is an alias for
`LinuxPatchReviewState` -- and the stage output structs: a review carries the
same shape of data whatever the project, and only the prompts and the stage
table differ. The dependency on `linux_patch_review` stays loose: the module
borrows types, validators, reducers and shared stages, never Linux prompt
text, and a private helper it needs becomes `pub` rather than being copied.

Eight analysis stages fan out -- goal, implementation, execution-flow,
resources, locking, security, hardware, performance. A planning stage may narrow the
fan-out; `locking` covers concurrency in userland too: the libevent callbacks
each daemon process runs on, signal handlers, and cooperating processes. When the series has earlier versions, the shared prior-feedback stages
audit what reviewers said about them alongside the analysis.

The system prompt carries the maintainer notes and code notes the worker
selects for the patch, in the same place as the Linux one. A maintainer note
applies when the patch touches one of its `paths` or a diff line names one of
its `symbols`, and every note that applies is loaded, so a PCI network driver
gets the device-driver, PCI and networking notes together. OpenBSD has no
generated code notes, so that block is empty.

A deduplication stage then clusters what the analysis raised, and verification
shards sort the clusters into findings, well-justified dismissals, and
inconclusive concerns; a raised concern is never dismissed at this stage. The
inconclusive concerns fan out to post-verification stages, which settle each
one with tools, including whether a later patch in the series resolves it. The
prior-attribution stage credits whoever raised a finding on an earlier
version, and the report stage turns the findings into a tech@ reply.

The consolidation follows the Linux workflow and uses its helpers and shared
stages rather than copies of them: the output validators that refuse a dropped
concern, the deduplication and verification shard stages, the batching of
inconclusive concerns by severity, and the prompt provenance that each analysis
stage stamps on its items, so that verification attaches the guides an item came
from. The verification instruction is a file like the other stage instructions,
which the shard stage registers through `OPENBSD_VERIFICATION_PROFILE`.

Reasoning effort follows the Linux workflow too. `[review] effort` runs
planning at the light level, the report at medium unless the
mode is low, verification and post-verification at the verification level, and
each analysis stage at the level the mode names; in `dynamic` mode the planner picks medium or
high per analysis stage, using the same schema, validator and reducer.

`workflows::stage_short_label`, `default_stage_count` and `planned_stages_from`
dispatch on `ProjectId`, so the progress display counts this workflow's stages.

### Reports

The report stage renders `stages/report.md` with `inline-template.md` attached.
Its output is checked structurally in Rust: plain text, no code fences, `> `
quoted context, a `commit <hash>` header and an `Author:` line. Rejection
feedback names `inline-template.md`, so the prompt set decides what the format
is.

### Pre-existing problems

A problem is pre-existing if it already existed at the baseline and could
already show up before the patch, even in a function the patch modifies without
fixing it. A problem that only the patch makes reachable, triggers or exposes
was introduced by it.

A pre-existing problem is reported with the review, at every severity.
`ProjectId::reports_preexisting_in_review()` is true for OpenBSD, which turns on
`report_preexisting` for every OpenBSD review, local or daemon-run, so verified
pre-existing findings stay among the findings. The report stage flags each one
inline ("This problem wasn't introduced by this patch, but..."), so a tech@
reader sees it is not the submitter's doing.

tech@ has no bug-tracker handoff, so a pre-existing problem never enters the bug
database. The daemon refuses to start with `linux_bug.enabled` under
`ProjectId::OpenBsd`, and every OpenBSD arm in the bug pipeline calls
`openbsd_bug_pipeline_unsupported()`, which that refusal keeps unreachable.

### Baselines

`BaselineRegistry` tries linux-next, and a stable tree for a release prefix in
the subject, unless the mainline remote is a known non-Linux project.
`is_non_linux_project_url` recognises OpenBSD remotes, so an OpenBSD review
goes straight to its mainline remote. An explicit `--baseline` that cannot be resolved warns and
falls back to HEAD; an unset baseline that fails to resolve is a genuine
repository error and propagates.

## Error Handling

- **A missing `@include` renders empty rather than failing.** This is what lets
  an optional guide be absent. The cost is that a *required* file going
  missing is silent, so it is caught by test instead: `tests/openbsd_prompts.rs`
  asserts the set carries `review-core.md`, every guide the stage table
  attaches, and a file for every stage the tables name, except deduplication,
  which runs the shared stage.
- **A maintainer note that fails to parse is skipped with a warning.** One bad
  note does not cost a review the others, but the review runs without it, so a
  test asserts every OpenBSD note loads.
- **An unregistered directive survives verbatim.** The renderer substitutes only
  the inclusions a template registered with `include_file()`, so an `@include`
  written into a template but never registered reaches the model as literal
  text. A test renders the system prompt and asserts no directive survives, and
  that the identity actually arrived -- a missing file renders empty, which the
  directive check alone cannot distinguish from a resolved one.
- **Path traversal.** An inclusion path that is absolute or contains a
  parent-directory component is refused by the renderer, the sink every include
  passes through.
- **Project mismatch.** A settings file naming a different project, or a
  database stamped for one, is fatal before any review work.

## Status

The OpenBSD prompt set, the `openbsd_patch_review` workflow,
`ProjectId::OpenBsd` and its dispatch are implemented. The prompt content is a
first draft pending review against `share/man/man9` and current `sys/`
practice.

Much of what the maintainer notes say describes how the code works -- lock
legends, the `PG_BUSY` protocol, lock order -- which belongs in generated code
notes, while maintainer notes are meant for policy and conventions. Each note is
split when code notes exist for its part of the tree.

Open, if a bug database is ever wanted for OpenBSD: what subsystem attribution
and bug access mean for a tree without MAINTAINERS. The source path
(`sys/dev/pci/`, `sys/uvm/`) is the natural analogue, and `[server.acl]` is
where access is decided.
