//! Smoke test that the OpenBSD prompt set is complete and loads cleanly.
//!
//! This does not run a review (no AI); it only confirms every file a review
//! renders is present, and that the files the review actually renders -- the
//! stage instructions -- come out of the OpenBSD directory rather than from
//! anywhere else.

use sashiko::notes::maintainer_notes::{diff_identifiers_all, load_maintainer_notes};
use sashiko::workflow::PromptTemplate;
use sashiko::workflows::openbsd_patch_review::{
    ANALYSIS_STAGES, CONSOLIDATION_STAGES, DEDUPLICATION,
};
use std::path::PathBuf;

/// The stage instruction files a review renders, named for the stage each one
/// belongs to.
///
/// Read from the workflow's own tables rather than restated here, so a stage
/// added to the workflow cannot escape this check: the file it needs is
/// required the moment the table names it, instead of leaving an unresolved
/// directive in a live prompt.
///
/// Deduplication is the one exception: it runs the shared stage, whose
/// instruction is written in Rust and names no project.
fn stage_names() -> Vec<&'static str> {
    ANALYSIS_STAGES
        .iter()
        .map(|s| s.name)
        .chain(
            CONSOLIDATION_STAGES
                .iter()
                .filter(|s| s.name != DEDUPLICATION.name)
                .map(|s| s.name),
        )
        .collect()
}

fn openbsd_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("projects/openbsd/prompts")
}

/// An `@include` naming a file that is absent resolves to nothing rather than
/// failing, which is right for an optional guide but would let a review run
/// with a silently empty stage instruction. Asserting the set is complete is
/// what turns that into a test failure instead of a quiet, useless review.
#[test]
fn openbsd_prompt_set_is_complete() {
    let base = openbsd_dir();
    let mut missing = Vec::new();
    let stage_guides = ANALYSIS_STAGES
        .iter()
        .flat_map(|s| s.guides.iter().copied());
    for required in std::iter::once("review-core.md").chain(stage_guides) {
        if !base.join(required).is_file() {
            missing.push(required.to_string());
        }
    }
    for stage in stage_names() {
        let rel = format!("stages/{stage}.md");
        if !base.join(&rel).is_file() {
            missing.push(rel);
        }
    }
    assert!(
        missing.is_empty(),
        "OpenBSD prompt set is missing: {missing:?}"
    );
}

#[tokio::test]
async fn openbsd_stage_prompts_load() {
    let base = openbsd_dir();
    for stage in stage_names() {
        let path = format!("stages/{stage}.md");
        let rendered = PromptTemplate::<()>::new(format!("@include(\"{path}\")"))
            .include_file(path)
            .render_for_model(&(), &base)
            .await
            .unwrap_or_else(|e| panic!("OpenBSD stage {stage} failed to render: {e}"));

        assert!(
            !rendered.contains("@include("),
            "OpenBSD stage {stage} did not resolve: {rendered}"
        );
        assert!(
            rendered.trim_start().starts_with('#'),
            "OpenBSD stage {stage} content missing its heading: {rendered}"
        );
        // Linux text in a rendered OpenBSD stage means the include resolved
        // against some other prompt set, which a check for non-empty output
        // cannot tell from a correct one.
        assert!(
            !rendered.contains("Linux"),
            "OpenBSD stage {stage} rendered Linux text: {rendered}"
        );
    }
}

/// The maintainer notes a patch gets, by name.
fn notes_for(files: &[&str], diff: &str) -> Vec<String> {
    let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
    let identifiers = diff_identifiers_all(diff);
    load_maintainer_notes(&openbsd_dir())
        .into_iter()
        .filter(|note| note.applies(&files, &identifiers))
        .map(|note| note.name)
        .collect()
}

/// Every note loads. A note that fails to parse is skipped with only a
/// warning, so the review would quietly run without it.
#[test]
fn openbsd_maintainer_notes_all_load() {
    let dir = openbsd_dir().join("maintainers");
    let shipped = std::fs::read_dir(&dir)
        .expect("maintainers directory")
        .filter(|e| {
            e.as_ref()
                .is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".md"))
        })
        .count();
    assert!(shipped > 0, "no OpenBSD maintainer notes at all");
    assert_eq!(load_maintainer_notes(&openbsd_dir()).len(), shipped);
}

/// Notes are chosen by the files and identifiers a patch touches, and every
/// note that matches is loaded, not only the most specific one.
#[test]
fn openbsd_maintainer_notes_select_by_path_and_symbol() {
    let uvm = notes_for(&["sys/uvm/uvm_fault.c"], "");
    assert!(uvm.contains(&"uvm".to_string()), "{uvm:?}");

    let driver = notes_for(
        &["sys/dev/pci/if_em.c"],
        "@@ -1 +1 @@\n-\tm_freem(m);\n+\tm_freem(m0);\n",
    );
    for name in ["drivers", "pci", "networking"] {
        assert!(driver.contains(&name.to_string()), "{name}: {driver:?}");
    }

    let audio = notes_for(&[], "+\t.trigger_output = azalia_trigger_output,\n");
    assert!(audio.contains(&"audio".to_string()), "{audio:?}");

    let syscall = notes_for(&["sys/kern/syscalls.master"], "");
    assert!(syscall.contains(&"syscall".to_string()), "{syscall:?}");

    for file in ["lib/libc/stdlib/malloc.c", "lib/librthread/rthread.c"] {
        let libc = notes_for(&[file], "");
        assert_eq!(libc, vec!["lib".to_string(), "libc".to_string()], "{file}");
    }
    let libutil = notes_for(&["lib/libutil/imsg.c"], "");
    assert_eq!(libutil, vec!["lib".to_string()]);

    let regress = notes_for(&["regress/sys/net/pf_forward/Makefile"], "");
    assert_eq!(regress, vec!["regress".to_string()]);

    let program = notes_for(&["usr.bin/ssh/ssh.c"], "+\tint x;\n");
    assert_eq!(program, vec!["programs".to_string()]);

    // The programs note goes by the C file extensions, so the Perl package
    // tools beside the C programs get no note.
    let unrelated = notes_for(&["usr.sbin/pkg_add/OpenBSD/PkgAdd.pm"], "+\tmy $x;\n");
    assert_eq!(unrelated, Vec::<String>::new());
}
