//! A git command waiting for a slot must not have started yet.
//!
//! Its own test binary, because it sets the process-wide limit to one slot.

use sashiko::git_limit;
use sashiko::git_ops::GitWorktree;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// True when a linked worktree of `repo` has an index. `git worktree add
/// --no-checkout` writes none; the checkout's `git reset --hard` writes it,
/// even in a sparse worktree that gets no files.
fn any_worktree_index(repo: &Path) -> bool {
    std::fs::read_dir(repo.join(".git/worktrees"))
        .is_ok_and(|entries| entries.flatten().any(|e| e.path().join("index").exists()))
}

#[tokio::test]
async fn test_a_checkout_starts_only_once_it_holds_a_slot() {
    git_limit::init_local(Some(1));

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let trees = tmp.path().join("trees");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&trees).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("tracked.c"), "int x;\n").unwrap();
    git(&repo, &["add", "tracked.c"]);
    git(&repo, &["commit", "-qm", "c"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(git_limit::with_slot(|| async move {
        held_tx.send(()).unwrap();
        release_rx.await.unwrap();
    }));
    held_rx.await.unwrap();

    let checkout = {
        let (repo, trees) = (repo.clone(), trees.clone());
        tokio::spawn(async move { GitWorktree::new(&repo, &head, Some(&trees)).await })
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!checkout.is_finished());
    assert!(
        !any_worktree_index(&repo),
        "the checkout ran while the only slot was held"
    );

    release_tx.send(()).unwrap();
    holder.await.unwrap().unwrap();
    let worktree = tokio::time::timeout(Duration::from_secs(30), checkout)
        .await
        .expect("the checkout never ran")
        .unwrap()
        .unwrap();
    assert!(any_worktree_index(&repo));
    assert_eq!(git(&worktree.path, &["ls-files"]), "tracked.c");
}
