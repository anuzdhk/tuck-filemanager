// SPDX-License-Identifier: GPL-3.0-or-later
//! Undo history. Every undo is itself non-destructive: things this app
//! created are moved to the trash, never deleted outright.

use std::path::PathBuf;

use crate::ops::{self, Mode, OpError};
use crate::trash::{Trash, TrashedItem};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Copy or move: (source, destination) per top-level item.
    Transferred { mode: Mode, pairs: Vec<(PathBuf, PathBuf)> },
    /// (old path, new path).
    Renamed(Vec<(PathBuf, PathBuf)>),
    Trashed(Vec<TrashedItem>),
    /// New folders, files, links or duplicates.
    Created(Vec<PathBuf>),
}

impl Action {
    /// "Undo Move to Trash" style label.
    pub fn label(&self) -> String {
        let n = |k: usize| if k == 1 { String::new() } else { format!(" of {k} Items") };
        match self {
            Action::Transferred { mode: Mode::Copy, pairs } => format!("Copy{}", n(pairs.len())),
            Action::Transferred { mode: Mode::Move, pairs } => format!("Move{}", n(pairs.len())),
            Action::Renamed(v) => format!("Rename{}", n(v.len())),
            Action::Trashed(v) => format!("Move to Trash{}", n(v.len())),
            Action::Created(v) => format!("New Item{}", if v.len() == 1 { String::new() } else { "s".into() }),
        }
    }
}

/// Reverse `action`. Returns the paths that now hold the restored items.
pub fn undo(action: &Action, trash: &Trash) -> Result<Vec<PathBuf>, Vec<OpError>> {
    reverse(action, trash).map(|r| r.restored)
}

/// What reversing an action did, and the action that would reverse it
/// again (for Redo).
#[derive(Debug)]
pub struct Reversed {
    pub restored: Vec<PathBuf>,
    pub inverse: Option<Action>,
}

/// Reverse `action`, and work out its own inverse so it can be redone.
/// Like undo, nothing is ever deleted outright: redoing a copy restores the
/// copies from the trash.
pub fn reverse(action: &Action, trash: &Trash) -> Result<Reversed, Vec<OpError>> {
    let mut errors = Vec::new();
    let mut restored = Vec::new();
    let mut inverse = None;
    match action {
        Action::Transferred { mode: Mode::Copy, pairs } => {
            let mut trashed = Vec::new();
            for (_, dst) in pairs {
                match trash.trash(dst) {
                    Ok(t) => trashed.push(t),
                    Err(e) => errors.push(e),
                }
            }
            inverse = Some(Action::Trashed(trashed));
        }
        Action::Transferred { mode: Mode::Move, pairs } => {
            let mut back = Vec::new();
            for (src, dst) in pairs.iter().rev() {
                let parent = src.parent().unwrap_or(std::path::Path::new("/"));
                let _ = std::fs::create_dir_all(parent);
                match ops::rename_noreplace(dst, src) {
                    Ok(()) => {
                        restored.push(src.clone());
                        // Reversing this moves it from src to dst again.
                        back.push((dst.clone(), src.clone()));
                    }
                    Err(_) => {
                        // Different device, or the name is taken now: move with keep-both.
                        let r = ops::transfer(
                            Mode::Move,
                            std::slice::from_ref(dst),
                            parent,
                            &mut ops::Fixed(ops::Resolution::KeepBoth),
                            &ops::Cancel::new(),
                        );
                        for (_, d) in r.done {
                            back.push((dst.clone(), d.clone()));
                            restored.push(d);
                        }
                        errors.extend(r.errors);
                    }
                }
            }
            inverse = Some(Action::Transferred { mode: Mode::Move, pairs: back });
        }
        Action::Renamed(v) => {
            let back: Vec<(PathBuf, String)> = v
                .iter()
                .map(|(old, new)| {
                    (new.clone(), old.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                })
                .collect();
            match ops::rename_many(&back) {
                Ok(done) => {
                    inverse = Some(Action::Renamed(done.iter().map(|(old, new)| (old.clone(), new.clone())).collect()));
                    restored.extend(done.into_iter().map(|(_, n)| n));
                }
                Err(e) => errors.push(e),
            }
        }
        Action::Trashed(items) => {
            for item in items {
                match trash.restore(item) {
                    Ok(p) => restored.push(p),
                    Err(e) => errors.push(e),
                }
            }
            // Reversing a restore trashes the items again.
            inverse = Some(Action::Created(restored.clone()));
        }
        Action::Created(paths) => {
            let mut trashed = Vec::new();
            for p in paths {
                match trash.trash(p) {
                    Ok(t) => trashed.push(t),
                    Err(e) => errors.push(e),
                }
            }
            inverse = Some(Action::Trashed(trashed));
        }
    }
    if errors.is_empty() { Ok(Reversed { restored, inverse }) } else { Err(errors) }
}

/// Bounded undo stack, shared by all windows.
#[derive(Debug, Default)]
pub struct History {
    stack: Vec<Action>,
    redo: Vec<Action>,
}

impl History {
    const LIMIT: usize = 100;

    pub fn push(&mut self, a: Action) {
        let empty = match &a {
            Action::Transferred { pairs, .. } => pairs.is_empty(),
            Action::Renamed(v) => v.is_empty(),
            Action::Trashed(v) => v.is_empty(),
            Action::Created(v) => v.is_empty(),
        };
        if empty {
            return;
        }
        // A new action makes the redo list meaningless.
        self.redo.clear();
        self.push_keep_redo(a);
    }

    /// Push the inverse of a redone action, keeping the rest of the redo list.
    pub fn push_keep_redo(&mut self, a: Action) {
        self.stack.push(a);
        if self.stack.len() > Self::LIMIT {
            self.stack.remove(0);
        }
    }

    pub fn push_redo(&mut self, a: Action) {
        self.redo.push(a);
    }

    pub fn pop_redo(&mut self) -> Option<Action> {
        self.redo.pop()
    }

    pub fn peek_redo(&self) -> Option<&Action> {
        self.redo.last()
    }

    pub fn pop(&mut self) -> Option<Action> {
        self.stack.pop()
    }

    pub fn peek(&self) -> Option<&Action> {
        self.stack.last()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Every file under `root` with its contents, and every empty folder.
    fn snapshot(root: &std::path::Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for e in fs::read_dir(root).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                let inner = snapshot(&p);
                if inner.is_empty() { out.push((p, String::new())) } else { out.extend(inner) }
            } else {
                let text = fs::read_to_string(&p).unwrap();
                out.push((p, text));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn undo_merge_only_reverses_what_it_added() {
        // Answers "merge" for folders, and `file` for files.
        struct Merge(ops::Resolution);
        impl ops::Observer for Merge {
            fn progress(&mut self, _: &ops::Progress) {}
            fn conflict(&mut self, c: &ops::ConflictInfo) -> (ops::Resolution, bool) {
                (if c.source_is_dir && c.dest_is_dir { ops::Resolution::Merge } else { self.0 }, false)
            }
        }
        for mode in [Mode::Copy, Mode::Move] {
            for file in [ops::Resolution::Skip, ops::Resolution::KeepBoth] {
                let d = tempfile::tempdir().unwrap();
                let p = d.path().join("files");
                let trash = Trash::with_home(d.path().join("Trash"));
                for (f, text) in [
                    ("src/dir/new.txt", "new"),
                    ("src/dir/same.txt", "incoming"),
                    ("src/dir/sub/deep.txt", "deep"),
                    ("src/dir/sub/same.txt", "incoming deep"),
                    ("src/dir/fresh/inner/x.txt", "x"),
                    ("src/plain.txt", "plain"),
                    ("dst/dir/precious.txt", "precious"),
                    ("dst/dir/same.txt", "existing"),
                    ("dst/dir/sub/same.txt", "existing deep"),
                ] {
                    fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
                    fs::write(p.join(f), text).unwrap();
                }
                let before = snapshot(&p);

                let r = ops::transfer(mode, &[p.join("src/dir"), p.join("src/plain.txt")], &p.join("dst"), &mut Merge(file), &ops::Cancel::new());
                assert!(r.errors.is_empty(), "{:?}", r.errors);
                assert_eq!(r.done.len(), 2);
                // A new folder counts once, not once per file inside it.
                assert!(r.placed.contains(&(p.join("src/dir/fresh"), p.join("dst/dir/fresh"))));
                assert!(!r.placed.iter().any(|(_, d)| d.starts_with(p.join("dst/dir/fresh/inner"))));
                let after = snapshot(&p);
                assert_ne!(before, after);

                let undone = reverse(&Action::Transferred { mode, pairs: r.placed }, &trash).unwrap();
                assert_eq!(snapshot(&p), before, "undo {mode:?} {file:?}");
                // Redo brings the merged files back (a redone move can leave
                // empty source folders behind).
                reverse(&undone.inverse.unwrap(), &trash).unwrap();
                let files = |v: Vec<(PathBuf, String)>| v.into_iter().filter(|(p, _)| p.is_file()).collect::<Vec<_>>();
                assert_eq!(files(snapshot(&p)), files(after), "redo {mode:?} {file:?}");
            }
        }
    }

    #[test]
    fn cancelled_merge_leaves_nothing_to_undo() {
        struct CancelOnFile;
        impl ops::Observer for CancelOnFile {
            fn progress(&mut self, _: &ops::Progress) {}
            fn conflict(&mut self, c: &ops::ConflictInfo) -> (ops::Resolution, bool) {
                (if c.source_is_dir { ops::Resolution::Merge } else { ops::Resolution::Cancel }, false)
            }
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for f in ["src/dir/a.txt", "src/dir/b.txt", "dst/dir/b.txt"] {
            fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
            fs::write(p.join(f), f).unwrap();
        }
        let before = snapshot(p);
        let r = ops::transfer(Mode::Move, &[p.join("src/dir")], &p.join("dst"), &mut CancelOnFile, &ops::Cancel::new());
        assert!(r.cancelled && r.done.is_empty() && r.placed.is_empty());
        assert_eq!(snapshot(p), before);
    }

    #[test]
    fn undo_each_kind() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let trash = Trash::with_home(p.join("Trash"));
        fs::create_dir(p.join("src")).unwrap();
        fs::create_dir(p.join("dst")).unwrap();
        fs::write(p.join("src/a.txt"), "a").unwrap();

        // Move, then undo: back where it was.
        let r = ops::transfer(Mode::Move, &[p.join("src/a.txt")], &p.join("dst"), &mut ops::Fixed(ops::Resolution::Skip), &ops::Cancel::new());
        let a = Action::Transferred { mode: Mode::Move, pairs: r.placed };
        assert_eq!(undo(&a, &trash).unwrap(), vec![p.join("src/a.txt")]);
        assert!(p.join("src/a.txt").exists() && !p.join("dst/a.txt").exists());

        // Copy, then undo: the copy goes to the trash, not oblivion.
        let r = ops::transfer(Mode::Copy, &[p.join("src/a.txt")], &p.join("dst"), &mut ops::Fixed(ops::Resolution::Skip), &ops::Cancel::new());
        undo(&Action::Transferred { mode: Mode::Copy, pairs: r.placed }, &trash).unwrap();
        assert!(!p.join("dst/a.txt").exists());
        assert_eq!(trash.list().len(), 1);

        // Rename, then undo.
        let new = ops::rename(&p.join("src/a.txt"), "b.txt").unwrap();
        undo(&Action::Renamed(vec![(p.join("src/a.txt"), new)]), &trash).unwrap();
        assert!(p.join("src/a.txt").exists());

        // Trash, then undo.
        let item = trash.trash(&p.join("src/a.txt")).unwrap();
        undo(&Action::Trashed(vec![item]), &trash).unwrap();
        assert_eq!(fs::read(p.join("src/a.txt")).unwrap(), b"a");

        // Create, then undo.
        let f = ops::create_folder(p, "New Folder").unwrap();
        undo(&Action::Created(vec![f.clone()]), &trash).unwrap();
        assert!(!f.exists());
    }

    #[test]
    fn move_undo_keeps_both_if_original_name_reused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let trash = Trash::with_home(p.join("Trash"));
        fs::create_dir(p.join("dst")).unwrap();
        fs::write(p.join("a.txt"), "moved").unwrap();
        let r = ops::transfer(Mode::Move, &[p.join("a.txt")], &p.join("dst"), &mut ops::Fixed(ops::Resolution::Skip), &ops::Cancel::new());
        fs::write(p.join("a.txt"), "newer").unwrap();
        let back = undo(&Action::Transferred { mode: Mode::Move, pairs: r.placed }, &trash).unwrap();
        assert_eq!(back, vec![p.join("a (2).txt")]);
        assert_eq!(fs::read(p.join("a.txt")).unwrap(), b"newer");
    }

    #[test]
    fn redo_each_kind() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let trash = Trash::with_home(p.join("Trash"));
        fs::create_dir(p.join("dst")).unwrap();
        fs::write(p.join("a.txt"), "a").unwrap();
        // Undo then redo, twice over, for each kind of action.
        let cycle = |a: Action, check_done: &dyn Fn(), check_undone: &dyn Fn()| {
            let mut a = a;
            for _ in 0..2 {
                let r = reverse(&a, &trash).expect("undo");
                check_undone();
                let inv = r.inverse.expect("inverse");
                let r2 = reverse(&inv, &trash).expect("redo");
                check_done();
                a = r2.inverse.expect("inverse of redo");
            }
        };
        // Move.
        let r = ops::transfer(Mode::Move, &[p.join("a.txt")], &p.join("dst"), &mut ops::Fixed(ops::Resolution::Skip), &ops::Cancel::new());
        cycle(
            Action::Transferred { mode: Mode::Move, pairs: r.placed },
            &|| assert!(p.join("dst/a.txt").exists() && !p.join("a.txt").exists()),
            &|| assert!(p.join("a.txt").exists() && !p.join("dst/a.txt").exists()),
        );
        // Copy.
        let r = ops::transfer(Mode::Copy, &[p.join("dst/a.txt")], p, &mut ops::Fixed(ops::Resolution::Skip), &ops::Cancel::new());
        cycle(
            Action::Transferred { mode: Mode::Copy, pairs: r.placed },
            &|| assert!(p.join("a.txt").exists()),
            &|| assert!(!p.join("a.txt").exists()),
        );
        // Rename.
        let new = ops::rename(&p.join("a.txt"), "b.txt").unwrap();
        cycle(
            Action::Renamed(vec![(p.join("a.txt"), new)]),
            &|| assert!(p.join("b.txt").exists() && !p.join("a.txt").exists()),
            &|| assert!(p.join("a.txt").exists() && !p.join("b.txt").exists()),
        );
        // Trash.
        let item = trash.trash(&p.join("b.txt")).unwrap();
        cycle(Action::Trashed(vec![item]), &|| assert!(!p.join("b.txt").exists()), &|| assert!(p.join("b.txt").exists()));
        // Create.
        let f = ops::create_folder(p, "New Folder").unwrap();
        cycle(Action::Created(vec![f.clone()]), &|| assert!(f.exists()), &|| assert!(!f.exists()));
    }

    #[test]
    fn redo_list_cleared_by_new_actions() {
        let mut h = History::default();
        h.push_redo(Action::Created(vec!["/a".into()]));
        h.push_keep_redo(Action::Created(vec!["/b".into()]));
        assert!(h.peek_redo().is_some());
        h.push(Action::Created(vec!["/c".into()]));
        assert!(h.pop_redo().is_none());
    }

    #[test]
    fn history_labels_and_limit() {
        let mut h = History::default();
        h.push(Action::Created(vec![]));
        assert!(h.peek().is_none(), "empty actions are ignored");
        for i in 0..150 {
            h.push(Action::Created(vec![PathBuf::from(format!("/{i}"))]));
        }
        assert_eq!(h.pop(), Some(Action::Created(vec![PathBuf::from("/149")])));
        assert_eq!(Action::Trashed(vec![]).label(), "Move to Trash of 0 Items");
        assert_eq!(
            Action::Transferred { mode: Mode::Move, pairs: vec![(PathBuf::new(), PathBuf::new())] }.label(),
            "Move"
        );
    }
}
