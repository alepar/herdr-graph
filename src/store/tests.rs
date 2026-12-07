use super::git::graph_signature;
use super::layout;
use super::slug::{slugify, unique_slug};
use super::*;
use crate::model::clone::CloneRecord;
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{
    ActionId, AnyId, AppId, CloneId, CloneLifecycle, CommitId, Lifecycle, OpId, RequestId,
    SCHEMA_VERSION, SeatId, TeamspaceId, TemplateId, TranscriptId,
};
use crate::ports::store::{RepoPath, Store, StoreError, read_record};
use chrono::TimeZone;
use std::collections::BTreeSet;

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn teamspace(name: &str) -> TeamspaceRecord {
    TeamspaceRecord {
        schema: SCHEMA_VERSION,
        id: TeamspaceId::new(),
        rev: 1,
        name: name.into(),
        name_history: vec![],
        lifecycle: Lifecycle::Dormant,
        retired: None,
        runtime: Default::default(),
        project_repo: None,
        default_manager: None,
        channel: Default::default(),
    }
}

fn seat(name: &str, ts: &TeamspaceId) -> SeatRecord {
    SeatRecord {
        schema: SCHEMA_VERSION,
        id: SeatId::new(),
        rev: 1,
        name: name.into(),
        name_history: vec![],
        teamspace: ts.clone(),
        lifecycle: Lifecycle::Dormant,
        retired: None,
        system_duty: None,
        template_ref: None,
        manager: None,
        applications: vec![],
        overrides: Default::default(),
        participation: Default::default(),
        activation: Default::default(),
        runtime: Default::default(),
        channel: Default::default(),
        reload_required: false,
        moved_out: false,
    }
}

fn clone_rec(name: &str, seat: &SeatId) -> CloneRecord {
    CloneRecord {
        schema: SCHEMA_VERSION,
        id: CloneId::new(),
        rev: 1,
        seat: seat.clone(),
        name: name.into(),
        name_history: vec![],
        lifecycle: CloneLifecycle::Active,
        retired: None,
        runtime: Default::default(),
        occupant: None,
        sessions: vec![],
        opt_outs: vec![],
        invitations: vec![],
        reload_required: false,
        threads_seat: None,
        threads_seat_history: vec![],
        seat_intent: None,
        seat_fact: None,
        key_reservation: None,
        keyless: false,
    }
}

fn toml_bytes<R: serde::Serialize>(r: &R) -> Vec<u8> {
    record::to_toml_bytes(r).unwrap()
}

fn new_instance() -> (tempfile::TempDir, GitStore) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("inst");
    crate::store::init::init_instance(&dir).unwrap();
    let store = GitStore::open(&dir).unwrap();
    (tmp, store)
}

/// Build the tree from head + edits, commit on top of head and move refs/heads/main.
fn commit_edits(store: &GitStore, edits: &EditSet, msg: &str) -> CommitId {
    let head = store.head().unwrap();
    let tree = store.build_tree(&head, edits).unwrap();
    store
        .with_repo(|r| {
            let sig = graph_signature()?;
            let parent = r.find_commit(git2::Oid::from_str(&head.0)?)?;
            let oid = r.commit(None, &sig, &sig, msg, &r.find_tree(tree)?, &[&parent])?;
            r.reference("refs/heads/main", oid, true, msg)?;
            Ok(CommitId(oid.to_string()))
        })
        .unwrap()
}

/// Commit a teamspace dir `teamspaces/<slug>` with its record; returns the record.
fn commit_teamspace(store: &GitStore, slug: &str, name: &str) -> TeamspaceRecord {
    let ts = teamspace(name);
    let mut e = EditSet::default();
    e.put(
        layout::teamspace_record(&layout::teamspace_dir(slug)),
        toml_bytes(&ts),
    );
    commit_edits(store, &e, "add teamspace");
    ts
}

mod slug {
    use super::*;

    #[test]
    fn slug_basic() {
        assert_eq!(slugify("Foreman Bot"), "foreman-bot");
        assert_eq!(slugify("  A__B  "), "a-b");
        assert_eq!(slugify("api/v2.1"), "api-v2-1");
    }

    #[test]
    fn slug_non_ascii_becomes_dash() {
        assert_eq!(slugify("Ünïcode"), "n-code");
    }

    #[test]
    fn slug_truncates_to_48() {
        assert_eq!(slugify(&"a".repeat(60)).len(), 48);
        // 47 alnum chars, then '-', then more: the 48th char is '-' and is trimmed.
        let name = format!("{}-{}", "a".repeat(47), "b".repeat(10));
        let s = slugify(&name);
        assert_eq!(s.len(), 47);
        assert!(!s.ends_with('-'));
    }

    #[test]
    fn slug_empty_becomes_x() {
        assert_eq!(slugify(""), "x");
        assert_eq!(slugify("!!!"), "x");
    }

    #[test]
    fn unique_slug_no_collision() {
        assert_eq!(
            unique_slug("Foreman", "01ABCD", &BTreeSet::new()),
            "foreman"
        );
    }

    #[test]
    fn unique_slug_collision_appends_lower_id6() {
        let taken: BTreeSet<String> = ["foreman".to_string()].into();
        assert_eq!(unique_slug("Foreman", "01ABCD", &taken), "foreman-01abcd");
    }
}

mod layout_paths {
    use super::*;

    #[test]
    fn layout_paths_exact() {
        let ts = TeamspaceId::new();
        let st = SeatId::new();
        let tsd = layout::teamspace_dir("alpha");
        let sd = layout::seat_dir(&tsd, "foreman");
        let cd = layout::clone_dir(&sd, "main");
        let tpl = layout::template_dir("pair");
        let app = AppId::new();
        let tr = TranscriptId::new();
        let rq = RequestId::new();
        let act = ActionId::new();
        let op = OpId::new();
        let at = chrono::Utc.with_ymd_and_hms(2026, 3, 9, 10, 0, 0).unwrap();
        let _ = &ts;
        assert_eq!(layout::graph_toml().as_str(), "graph.toml");
        assert_eq!(layout::teamspaces_root().as_str(), "teamspaces");
        assert_eq!(tsd.as_str(), "teamspaces/alpha");
        assert_eq!(
            layout::teamspace_record(&tsd).as_str(),
            "teamspaces/alpha/teamspace.toml"
        );
        assert_eq!(sd.as_str(), "teamspaces/alpha/seats/foreman");
        assert_eq!(
            layout::seat_record(&sd).as_str(),
            "teamspaces/alpha/seats/foreman/seat.toml"
        );
        assert_eq!(cd.as_str(), "teamspaces/alpha/seats/foreman/clones/main");
        assert_eq!(
            layout::clone_record(&cd).as_str(),
            "teamspaces/alpha/seats/foreman/clones/main/clone.toml"
        );
        assert_eq!(tpl.as_str(), "templates/pair");
        assert_eq!(
            layout::template_record(&tpl).as_str(),
            "templates/pair/template.toml"
        );
        assert_eq!(
            layout::member_agents_md(&tpl, "lead").as_str(),
            "templates/pair/members/lead/AGENTS.md"
        );
        assert_eq!(
            layout::application_record(&app).as_str(),
            format!("applications/{app}.toml")
        );
        assert_eq!(
            layout::transcript_record(&st, &tr).as_str(),
            format!("transcripts/{st}/{tr}.toml")
        );
        assert_eq!(
            layout::request_record(&rq).as_str(),
            format!("mutations/transcript-processing/{rq}.toml")
        );
        assert_eq!(
            layout::action_record(at, &act).as_str(),
            format!("mutations/undoable-actions/2026-03/{act}.toml")
        );
        assert_eq!(
            layout::operation_record(at, &op).as_str(),
            format!("mutations/graph-changes/2026-03/{op}.toml")
        );
    }

    #[test]
    fn archive_paths_use_lower_id6() {
        let ts = TeamspaceId::new();
        let st = SeatId::new();
        let tsd = layout::teamspace_dir("alpha");
        assert_eq!(
            layout::archived_teamspace_dir("alpha", &ts).as_str(),
            format!("archive/teamspaces/alpha-{}", ts.suffix6().to_lowercase())
        );
        assert_eq!(
            layout::archived_seat_dir(&tsd, "foreman", &st).as_str(),
            format!(
                "teamspaces/alpha/archive/seats/foreman-{}",
                st.suffix6().to_lowercase()
            )
        );
    }

    #[test]
    fn action_and_operation_paths_use_year_month() {
        let act = ActionId::new();
        let op = OpId::new();
        let dec = chrono::Utc
            .with_ymd_and_hms(2025, 12, 31, 23, 59, 59)
            .unwrap();
        let jan = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert!(
            layout::action_record(dec, &act)
                .as_str()
                .starts_with("mutations/undoable-actions/2025-12/")
        );
        assert!(
            layout::action_record(jan, &act)
                .as_str()
                .starts_with("mutations/undoable-actions/2026-01/")
        );
        assert!(
            layout::operation_record(dec, &op)
                .as_str()
                .starts_with("mutations/graph-changes/2025-12/")
        );
        assert!(
            layout::operation_record(jan, &op)
                .as_str()
                .starts_with("mutations/graph-changes/2026-01/")
        );
    }
}

mod tree {
    use super::*;

    /// Instance with teamspace `t` (rev 1) and seat `foreman` committed; returns (guard, store, seat).
    fn with_seat(rev: u64) -> (tempfile::TempDir, GitStore, SeatRecord) {
        let (tmp, store) = new_instance();
        let ts = commit_teamspace(&store, "t", "T");
        let mut st = seat("Foreman", &ts.id);
        st.rev = rev;
        let sd = layout::seat_dir(&layout::teamspace_dir("t"), "foreman");
        let mut e = EditSet::default();
        e.put(layout::seat_record(&sd), toml_bytes(&st));
        e.put(sd.join("AGENTS.md").unwrap(), b"hello".to_vec());
        e.put(sd.join("notes/a.md").unwrap(), b"note".to_vec());
        commit_edits(&store, &e, "add seat");
        (tmp, store, st)
    }

    #[test]
    fn overlay_reads_through_edits() {
        let (_t, store, _st) = with_seat(1);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let f = rp("teamspaces/t/seats/foreman/AGENTS.md");
        assert_eq!(ov.read_file(&f).unwrap().unwrap(), b"hello");
        ov.put_file(f.clone(), b"changed".to_vec());
        assert_eq!(ov.read_file(&f).unwrap().unwrap(), b"changed");
        // The base is untouched.
        assert_eq!(store.read_file(ov.base(), &f).unwrap().unwrap(), b"hello");
    }

    #[test]
    fn overlay_delete_hides_base_file() {
        let (_t, store, _st) = with_seat(1);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let f = rp("teamspaces/t/seats/foreman/AGENTS.md");
        ov.delete_file(&f);
        assert_eq!(ov.read_file(&f).unwrap(), None);
        let names: Vec<_> = ov
            .list_dir(&rp("teamspaces/t/seats/foreman"))
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(!names.contains(&"AGENTS.md".to_string()), "{names:?}");
        assert!(names.contains(&"seat.toml".to_string()));
    }

    #[test]
    fn overlay_list_dir_merges_and_drops_empty_dirs() {
        let (_t, store, _st) = with_seat(1);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let sd = rp("teamspaces/t/seats/foreman");
        ov.put_file(rp("teamspaces/t/seats/foreman/new/x.md"), b"x".to_vec());
        ov.delete_file(&rp("teamspaces/t/seats/foreman/notes/a.md"));
        let entries = ov.list_dir(&sd).unwrap();
        let find = |n: &str| entries.iter().find(|e| e.name == n).map(|e| e.kind);
        assert_eq!(find("new"), Some(crate::ports::store::EntryKind::Dir));
        assert_eq!(
            find("notes"),
            None,
            "dir whose files are all deleted disappears: {entries:?}"
        );
        assert_eq!(
            find("AGENTS.md"),
            Some(crate::ports::store::EntryKind::File)
        );
    }

    #[test]
    fn overlay_move_dir_moves_all_files() {
        let (_t, store, _st) = with_seat(1);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let from = rp("teamspaces/t/seats/foreman");
        let to = rp("teamspaces/t/seats/lead");
        let moved = ov.move_dir(&from, &to).unwrap();
        assert_eq!(moved.len(), 3);
        assert_eq!(
            ov.read_file(&rp("teamspaces/t/seats/lead/notes/a.md"))
                .unwrap()
                .unwrap(),
            b"note"
        );
        assert_eq!(
            ov.read_file(&rp("teamspaces/t/seats/lead/AGENTS.md"))
                .unwrap()
                .unwrap(),
            b"hello"
        );
        assert!(ov.files_under(&from).unwrap().is_empty());
        assert_eq!(ov.files_under(&to).unwrap().len(), 3);
        // Applying the edits to the repo leaves no old directory behind.
        let c = commit_edits(&store, ov.edits(), "move");
        assert!(store.list_dir(&c, &from).unwrap().is_empty());
        assert_eq!(
            store
                .read_file(&c, &rp("teamspaces/t/seats/lead/notes/a.md"))
                .unwrap()
                .unwrap(),
            b"note"
        );
    }

    #[test]
    fn overlay_put_record_bumps_rev_once() {
        let (_t, store, st) = with_seat(3);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let p = rp("teamspaces/t/seats/foreman/seat.toml");
        let mut rec = st.clone();
        ov.put_record(p.clone(), &mut rec).unwrap();
        assert_eq!(rec.rev, 4);
        rec.name = "Foreman2".into();
        ov.put_record(p.clone(), &mut rec).unwrap();
        let back: SeatRecord = ov.read_record(&p).unwrap().unwrap();
        assert_eq!(back.rev, 4);
        assert_eq!(back.name, "Foreman2");
    }

    #[test]
    fn overlay_put_record_refuses_a_second_record_for_an_existing_id() {
        let (_t, store, st) = with_seat(3);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let mut rec = st.clone();
        let err = ov
            .put_record(rp("teamspaces/t/seats/other/seat.toml"), &mut rec)
            .unwrap_err();
        match err {
            StoreError::Corrupt { reason, .. } => {
                assert!(reason.contains(&st.id.to_string()), "{reason}")
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }
        assert!(
            ov.read_file(&rp("teamspaces/t/seats/other/seat.toml"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn overlay_put_record_after_move_dir_is_allowed() {
        let (_t, store, st) = with_seat(3);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        ov.move_dir(
            &rp("teamspaces/t/seats/foreman"),
            &rp("teamspaces/t/seats/moved"),
        )
        .unwrap();
        let mut rec = st.clone();
        ov.put_record(rp("teamspaces/t/seats/moved/seat.toml"), &mut rec)
            .unwrap();
        assert_eq!(rec.rev, 4);
    }

    #[test]
    fn overlay_put_record_new_object_gets_rev_1() {
        let (_t, store, _st) = with_seat(1);
        let mut ov = Overlay::new(&store, store.head().unwrap());
        let ts = teamspace("Fresh");
        let mut rec = seat("New", &ts.id);
        rec.rev = 99;
        ov.put_record(rp("teamspaces/t/seats/new/seat.toml"), &mut rec)
            .unwrap();
        assert_eq!(rec.rev, 1);
    }
}

mod git {
    use super::*;
    use crate::store::layout::{self, taken_slugs};

    #[test]
    fn open_rejects_non_instance() {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).unwrap();
        assert!(matches!(
            GitStore::open(tmp.path()),
            Err(StoreError::NoInstance(_))
        ));
        let plain = tempfile::tempdir().unwrap();
        assert!(matches!(
            GitStore::open(plain.path()),
            Err(StoreError::NoInstance(_))
        ));
    }

    #[test]
    fn read_at_old_commit_returns_that_revision() {
        let (_t, store) = new_instance();
        let ts = teamspace("T");
        let mut st = seat("a", &ts.id);
        let path = layout::seat_record(&layout::seat_dir(&layout::teamspace_dir("t"), "a"));
        let mut e = EditSet::default();
        e.put(path.clone(), toml_bytes(&st));
        let c1 = commit_edits(&store, &e, "c1");
        st.name = "b".into();
        st.rev = 2;
        let mut e = EditSet::default();
        e.put(path.clone(), toml_bytes(&st));
        let c2 = commit_edits(&store, &e, "c2");

        let old: SeatRecord = read_record(&store, &c1, &path).unwrap().unwrap();
        assert_eq!((old.name.as_str(), old.rev), ("a", 1));
        let new: SeatRecord = read_record(&store, &c2, &path).unwrap().unwrap();
        assert_eq!((new.name.as_str(), new.rev), ("b", 2));
        assert_eq!(store.head().unwrap(), c2);

        // Hand-editing the working tree never changes what readers see.
        let on_disk = store.root().join(path.as_str());
        std::fs::create_dir_all(on_disk.parent().unwrap()).unwrap();
        std::fs::write(&on_disk, "garbage = true").unwrap();
        let still: SeatRecord = read_record(&store, &c2, &path).unwrap().unwrap();
        assert_eq!(still.name, "b");
        assert!(store.blob_hash(&c1, &path).unwrap() != store.blob_hash(&c2, &path).unwrap());
    }

    #[test]
    fn read_unknown_commit_is_error() {
        let (_t, store) = new_instance();
        let bad = CommitId("0".repeat(40));
        assert!(matches!(
            store.read_file(&bad, &rp("graph.toml")),
            Err(StoreError::UnknownCommit(_))
        ));
        let junk = CommitId("zz".into());
        assert!(matches!(
            store.list_dir(&junk, &rp("")),
            Err(StoreError::UnknownCommit(_))
        ));
    }

    #[test]
    fn rename_moves_path() {
        let (_t, store) = new_instance();
        let ts = commit_teamspace(&store, "t", "T");
        let tsd = layout::teamspace_dir("t");
        let mut st = seat("Foreman", &ts.id);
        let sd = layout::seat_dir(&tsd, "foreman");
        let mut e = EditSet::default();
        e.put(layout::seat_record(&sd), toml_bytes(&st));
        e.put(sd.join("AGENTS.md").unwrap(), b"rules".to_vec());
        let c1 = commit_edits(&store, &e, "seat");

        let mut ov = Overlay::new(&store, c1.clone());
        st.name = "Lead".into();
        let taken = taken_slugs(&ov, &tsd.join("seats").unwrap()).unwrap();
        let slug = unique_slug(&st.name, st.id.suffix6(), &taken);
        assert_eq!(slug, "lead");
        let new_dir = layout::seat_dir(&tsd, &slug);
        ov.move_dir(&sd, &new_dir).unwrap();
        ov.put_record(layout::seat_record(&new_dir), &mut st)
            .unwrap();
        let c2 = commit_edits(&store, &ov.into_edits(), "rename");

        let id = st.id.to_any();
        let new_loc = store.locate(&c2, &id).unwrap().unwrap();
        assert_eq!(
            new_loc.record_path.as_str(),
            "teamspaces/t/seats/lead/seat.toml"
        );
        assert_eq!(new_loc.folder.as_str(), "teamspaces/t/seats/lead");
        let old_loc = store.locate(&c1, &id).unwrap().unwrap();
        assert_eq!(
            old_loc.record_path.as_str(),
            "teamspaces/t/seats/foreman/seat.toml"
        );
        assert_eq!(
            store
                .read_file(&c2, &rp("teamspaces/t/seats/lead/AGENTS.md"))
                .unwrap()
                .unwrap(),
            b"rules"
        );
        assert_eq!(
            store
                .read_file(&c2, &rp("teamspaces/t/seats/foreman/AGENTS.md"))
                .unwrap(),
            None
        );
        let moved: SeatRecord = read_record(&store, &c2, &new_loc.record_path)
            .unwrap()
            .unwrap();
        assert_eq!((moved.name.as_str(), moved.rev), ("Lead", 2));
    }

    #[test]
    fn rename_collision_gets_suffix() {
        let (_t, store) = new_instance();
        let ts = commit_teamspace(&store, "t", "T");
        let tsd = layout::teamspace_dir("t");
        let mut a = seat("A", &ts.id);
        let mut b = seat("B", &ts.id);
        let mut e = EditSet::default();
        e.put(
            layout::seat_record(&layout::seat_dir(&tsd, "a")),
            toml_bytes(&a),
        );
        e.put(
            layout::seat_record(&layout::seat_dir(&tsd, "b")),
            toml_bytes(&b),
        );
        let c1 = commit_edits(&store, &e, "seats");

        let mut ov = Overlay::new(&store, c1);
        let seats = tsd.join("seats").unwrap();
        let mut slugs = vec![];
        for (rec, old) in [(&mut a, "a"), (&mut b, "b")] {
            rec.name = "Lead".into();
            let taken = taken_slugs(&ov, &seats).unwrap();
            let slug = unique_slug(&rec.name, rec.id.suffix6(), &taken);
            let nd = layout::seat_dir(&tsd, &slug);
            ov.move_dir(&layout::seat_dir(&tsd, old), &nd).unwrap();
            ov.put_record(layout::seat_record(&nd), rec).unwrap();
            slugs.push(slug);
        }
        assert_eq!(slugs[0], "lead");
        assert_eq!(slugs[1], format!("lead-{}", b.id.suffix6().to_lowercase()));
        let c2 = commit_edits(&store, &ov.into_edits(), "renames");
        let loc = store.locate(&c2, &b.id.to_any()).unwrap().unwrap();
        assert_eq!(
            loc.folder.as_str(),
            format!("teamspaces/t/seats/{}", slugs[1])
        );
    }

    #[test]
    fn archive_paths_and_locate_archived() {
        let (_t, store) = new_instance();
        let ts = commit_teamspace(&store, "t", "T");
        let tsd = layout::teamspace_dir("t");
        let st = seat("Foreman", &ts.id);
        let sd = layout::seat_dir(&tsd, "foreman");
        let cl = clone_rec("main", &st.id);
        let mut e = EditSet::default();
        e.put(layout::seat_record(&sd), toml_bytes(&st));
        e.put(
            layout::clone_record(&layout::clone_dir(&sd, "main")),
            toml_bytes(&cl),
        );
        let c1 = commit_edits(&store, &e, "seat");

        // Archive the seat inside its teamspace.
        let mut ov = Overlay::new(&store, c1);
        let asd = layout::archived_seat_dir(&tsd, "foreman", &st.id);
        ov.move_dir(&sd, &asd).unwrap();
        let c2 = commit_edits(&store, &ov.into_edits(), "retire seat");
        let loc = store.locate(&c2, &st.id.to_any()).unwrap().unwrap();
        assert_eq!(loc.folder, asd);
        let view = store.at(&c2);
        let seats = layout::list_seats(&view, &tsd).unwrap();
        assert_eq!(seats.len(), 1);
        assert_eq!(seats[0].0.folder, asd);
        let cloc = store.locate(&c2, &cl.id.to_any()).unwrap().unwrap();
        assert!(cloc.record_path.as_str().starts_with(asd.as_str()));

        // Archive the whole teamspace: its seats and clones are still found.
        let mut ov = Overlay::new(&store, c2);
        let ats = layout::archived_teamspace_dir("t", &ts.id);
        ov.move_dir(&tsd, &ats).unwrap();
        let c3 = commit_edits(&store, &ov.into_edits(), "retire teamspace");
        let tloc = store.locate(&c3, &ts.id.to_any()).unwrap().unwrap();
        assert_eq!(tloc.folder, ats);
        let view = store.at(&c3);
        let all = layout::all_seats(&view).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].0.record_path.as_str().starts_with(ats.as_str()));
        assert_eq!(layout::all_clones(&view).unwrap().len(), 1);
        assert!(
            layout::list_teamspaces(&view)
                .unwrap()
                .iter()
                .all(|(l, _)| l.folder == ats)
        );
    }

    #[test]
    fn locate_each_kind() {
        use crate::model::action::{ActionKind, ActionRecord};
        use crate::model::application::{ApplicationRecord, CreatedBy};
        use crate::model::request::{ProcessingRequest, RequestStatus};
        use crate::model::template::TemplateRecord;
        use crate::model::transcript::TranscriptRecord;
        use crate::model::{ByteRange, NsId};

        let (_t, store) = new_instance();
        let at = chrono::Utc.with_ymd_and_hms(2026, 3, 9, 10, 0, 0).unwrap();
        let seat_id = SeatId::new();
        let tpl = TemplateRecord {
            kind: crate::model::template::TemplateKind::Team,
            schema: 1,
            id: TemplateId::new(),
            rev: 1,
            name: "Pair".into(),
            name_history: vec![],
            defaults: Default::default(),
            members: vec![],
            relationships: vec![],
            copied_from: None,
        };
        let app = ApplicationRecord {
            schema: 1,
            id: AppId::new(),
            rev: 1,
            name: "app".into(),
            template: tpl.id.clone(),
            teamspace: TeamspaceId::new(),
            lifecycle: Default::default(),
            retired: None,
            member_map: Default::default(),
            additions: vec![],
            exclusions: vec![],
            reused: vec![],
            contributions: Default::default(),
            created_by: CreatedBy {
                op: OpId::new(),
                action: ActionId::new(),
            },
        };
        let rq = ProcessingRequest {
            schema: 1,
            id: RequestId::new(),
            rev: 1,
            transcript: TranscriptId::new(),
            range: ByteRange { start: 0, end: 10 },
            status: RequestStatus::Pending,
            unresolved: None,
            undeliverable: None,
            created_by_op: OpId::new(),
            delivery: Default::default(),
            result: None,
        };
        let tr = TranscriptRecord {
            schema: 1,
            id: TranscriptId::new(),
            rev: 1,
            transcript_path: "/x".into(),
            native_session: NsId::new(),
            seat: seat_id.clone(),
            clone: CloneId::new(),
            capture_attribution: None,
            source_seat_summaries_enabled_at_capture: false,
            coverage: vec![],
            gaps: vec![],
            unresolved: None,
        };
        let act = ActionRecord {
            schema: 1,
            id: ActionId::new(),
            rev: 1,
            kind: ActionKind::Retire,
            at,
            ops: vec![],
            affected: vec![],
            retired: vec![],
            already_retired: vec![],
            compensation: Default::default(),
            undoes: None,
            undone_by: vec![],
        };
        let mut e = EditSet::default();
        let tpl_path = layout::template_record(&layout::template_dir("pair"));
        let app_path = layout::application_record(&app.id);
        let rq_path = layout::request_record(&rq.id);
        let tr_path = layout::transcript_record(&seat_id, &tr.id);
        let act_path = layout::action_record(at, &act.id);
        e.put(tpl_path.clone(), toml_bytes(&tpl));
        e.put(app_path.clone(), toml_bytes(&app));
        e.put(rq_path.clone(), toml_bytes(&rq));
        e.put(tr_path.clone(), toml_bytes(&tr));
        e.put(act_path.clone(), toml_bytes(&act));
        let c = commit_edits(&store, &e, "records");

        let want = |id: AnyId, path: &RepoPath| {
            let loc = store
                .locate(&c, &id)
                .unwrap()
                .unwrap_or_else(|| panic!("{id} not located"));
            assert_eq!(&loc.record_path, path);
            assert_eq!(loc.id, id);
        };
        want(tpl.id.to_any(), &tpl_path);
        want(app.id.to_any(), &app_path);
        want(rq.id.to_any(), &rq_path);
        want(tr.id.to_any(), &tr_path);
        want(act.id.to_any(), &act_path);
        assert_eq!(
            store
                .locate(&c, &act.id.to_any())
                .unwrap()
                .unwrap()
                .folder
                .as_str(),
            "mutations/undoable-actions/2026-03"
        );
        // Legacy and new records coexist; the ID remains authoritative.
        let mut legacy_rq = rq.clone();
        legacy_rq.id = RequestId::new();
        let old_rq_path = RepoPath::new(&format!("requests/{}.toml", legacy_rq.id)).unwrap();
        let mut mixed = EditSet::default();
        mixed.put(old_rq_path.clone(), toml_bytes(&legacy_rq));
        let mixed_head = commit_edits(&store, &mixed, "legacy request");
        let mixed_view = store.at(&mixed_head);
        assert_eq!(layout::list_requests(&mixed_view).unwrap().len(), 2);
        assert_eq!(
            layout::locate(&mixed_view, &legacy_rq.id.to_any())
                .unwrap()
                .unwrap()
                .record_path,
            old_rq_path
        );
        let mut duplicate = EditSet::default();
        duplicate.put(
            layout::request_record(&legacy_rq.id),
            toml_bytes(&legacy_rq),
        );
        let dup_head = commit_edits(&store, &duplicate, "duplicate ID");
        let dup_view = store.at(&dup_head);
        assert!(
            layout::list_requests(&dup_view).is_err(),
            "duplicate IDs must be rejected"
        );
        assert!(layout::locate(&dup_view, &legacy_rq.id.to_any()).is_err());
        let new_tr_path = layout::transcript_registration_record(
            "../Team / Ω",
            &TeamspaceId::new(),
            "../../ Seat_!",
            &seat_id,
            &tr.id,
        );
        assert!(new_tr_path.as_str().starts_with("transcripts/team-ts_"));
        assert!(new_tr_path.as_str().contains(&format!("/seat-{seat_id}/")));
        let mut duplicate_tr = Overlay::new(&store, c.clone());
        duplicate_tr.put_file(new_tr_path, toml_bytes(&tr));
        assert!(
            layout::list_transcripts(&duplicate_tr)
                .unwrap_err()
                .to_string()
                .contains("duplicate ID")
        );
        assert!(layout::locate(&duplicate_tr, &tr.id.to_any()).is_err());
        let mut duplicate_act = Overlay::new(&store, c.clone());
        duplicate_act.put_file(
            rp(&format!("actions/2026-03/{}.toml", act.id)),
            toml_bytes(&act),
        );
        assert!(
            layout::list_actions(&duplicate_act)
                .unwrap_err()
                .to_string()
                .contains("duplicate ID")
        );
        assert!(layout::locate(&duplicate_act, &act.id.to_any()).is_err());
        let op = OpId::new();
        let op_bytes = format!("schema = 1\nid = '{op}'\nrev = 1\nkind = 'bookkeeping'\nsummary = 'old operation'\nstate = 'committed'\nadmitted_at = '2026-03-09T10:00:00Z'\n[requester]\n").into_bytes();
        let mut operations = Overlay::new(&store, c.clone());
        let old_op_path = rp(&format!("operations/2026-03/{op}.toml"));
        operations.put_file(old_op_path.clone(), op_bytes.clone());
        assert_eq!(
            layout::locate(&operations, &op.to_any())
                .unwrap()
                .unwrap()
                .record_path,
            old_op_path
        );
        operations.put_file(layout::operation_record(at, &op), op_bytes);
        assert!(
            layout::list_operations(&operations)
                .unwrap_err()
                .to_string()
                .contains("duplicate ID")
        );
        assert!(layout::locate(&operations, &op.to_any()).is_err());
        // Absent objects, and kinds that are not standalone objects.
        assert_eq!(store.locate(&c, &OpId::new().to_any()).unwrap(), None);
        assert_eq!(
            store
                .locate(&c, &crate::model::MemberId::new().to_any())
                .unwrap(),
            None
        );
        assert_eq!(store.locate(&c, &NsId::new().to_any()).unwrap(), None);
        // Enumerators agree.
        let view = store.at(&c);
        assert_eq!(layout::list_templates(&view).unwrap().len(), 1);
        assert_eq!(layout::list_applications(&view).unwrap().len(), 1);
        assert_eq!(layout::list_requests(&view).unwrap().len(), 1);
        assert_eq!(layout::list_transcripts(&view).unwrap().len(), 1);
        assert_eq!(layout::list_actions(&view).unwrap().len(), 1);
        assert_eq!(layout::list_operations(&view).unwrap().len(), 0);
    }

    #[test]
    fn build_tree_applies_puts_and_deletes() {
        let (_t, store) = new_instance();
        let mut e = EditSet::default();
        e.put(rp("a/b/one.txt"), b"1".to_vec());
        e.put(rp("a/two.txt"), b"2".to_vec());
        let c1 = commit_edits(&store, &e, "add");

        let mut e = EditSet::default();
        e.put(rp("a/two.txt"), b"22".to_vec());
        e.put(rp("c.txt"), b"3".to_vec());
        e.delete(rp("a/b/one.txt"));
        e.delete(rp("never/existed.txt"));
        let c2 = commit_edits(&store, &e, "edit");

        assert_eq!(
            store.read_file(&c2, &rp("a/two.txt")).unwrap().unwrap(),
            b"22"
        );
        assert_eq!(store.read_file(&c2, &rp("c.txt")).unwrap().unwrap(), b"3");
        assert_eq!(store.read_file(&c2, &rp("a/b/one.txt")).unwrap(), None);
        assert!(
            store.list_dir(&c2, &rp("a/b")).unwrap().is_empty(),
            "empty dir is pruned"
        );
        // Old commit unchanged; untouched files carried over.
        assert_eq!(
            store.read_file(&c1, &rp("a/b/one.txt")).unwrap().unwrap(),
            b"1"
        );
        assert!(store.read_file(&c2, &rp(".gitignore")).unwrap().is_some());
        // build_tree alone moves no ref.
        assert_eq!(store.head().unwrap(), c2);
        let before = store.head().unwrap();
        let mut e = EditSet::default();
        e.put(rp("zzz"), vec![]);
        store.build_tree(&before, &e).unwrap();
        assert_eq!(store.head().unwrap(), before);
    }

    #[test]
    fn corrupt_record_is_error() {
        let (_t, store) = new_instance();
        let ts = commit_teamspace(&store, "t", "T");
        let _ = ts;
        let mut e = EditSet::default();
        e.put(
            rp("teamspaces/t/seats/bad/seat.toml"),
            b"this is = not [valid".to_vec(),
        );
        let c = commit_edits(&store, &e, "bad");
        let view = store.at(&c);
        let err = layout::all_seats(&view).unwrap_err();
        assert!(
            matches!(&err, StoreError::Corrupt { path, .. } if path == "teamspaces/t/seats/bad/seat.toml"),
            "{err:?}"
        );
    }

    #[test]
    fn list_filters_non_toml_and_missing_records() {
        let (_t, store) = new_instance();
        commit_teamspace(&store, "t", "T");
        let mut e = EditSet::default();
        e.put(
            rp("teamspaces/t/seats/empty/notes.md"),
            b"no seat.toml here".to_vec(),
        );
        let c = commit_edits(&store, &e, "dir without record");
        assert!(layout::all_seats(&store.at(&c)).unwrap().is_empty());
        assert_eq!(layout::list_teamspaces(&store.at(&c)).unwrap().len(), 1);
    }
}

mod init {
    use super::*;
    use crate::store::init::{UserConfigOutcome, init_instance, write_user_config};

    #[test]
    fn init_creates_valid_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inst");
        let c = init_instance(&dir).unwrap();
        let store = GitStore::open(&dir).unwrap();
        assert_eq!(store.head().unwrap(), c);
        let g = layout::read_graph(&store.at(&c)).unwrap();
        assert_eq!(g.schema_version, 1);
        assert!(!g.instance_id.is_empty());
        let ignore = store.read_file(&c, &rp(".gitignore")).unwrap().unwrap();
        assert!(
            String::from_utf8(ignore)
                .unwrap()
                .contains("/.graph-local/")
        );
        for keep in [
            "teamspaces/.gitkeep",
            "templates/.gitkeep",
            "rules/.gitkeep",
        ] {
            assert!(store.read_file(&c, &rp(keep)).unwrap().is_some(), "{keep}");
        }
        assert!(dir.join(".graph-local").is_dir());
        store
            .with_repo(|r| {
                assert_eq!(
                    r.find_reference("HEAD")?.symbolic_target(),
                    Some("refs/heads/main")
                );
                let mut so = git2::StatusOptions::new();
                so.include_ignored(false).include_untracked(true);
                let st = r.statuses(Some(&mut so))?;
                let dirty: Vec<_> = st
                    .iter()
                    .map(|e| (e.path().map(str::to_owned), e.status()))
                    .collect();
                assert!(dirty.is_empty(), "working tree must be clean: {dirty:?}");
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn init_refuses_existing_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inst");
        init_instance(&dir).unwrap();
        match init_instance(&dir) {
            Err(StoreError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists),
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
    }

    #[test]
    fn write_user_config_outcomes() {
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("inst-a");
        let b = home.path().join("inst-b");
        let cfg = home.path().join(".config/herdr-graph/config.toml");
        assert_eq!(
            write_user_config(home.path(), &a).unwrap(),
            UserConfigOutcome::Written(cfg.clone())
        );
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains(a.to_str().unwrap()));
        assert_eq!(
            write_user_config(home.path(), &a).unwrap(),
            UserConfigOutcome::AlreadyPointsHere(cfg.clone())
        );
        assert_eq!(
            write_user_config(home.path(), &b).unwrap(),
            UserConfigOutcome::LeftExisting(cfg.clone())
        );
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            text,
            "existing config is never overwritten"
        );
    }
}

mod graph_id {
    use super::*;
    use crate::model::graph::GraphRecord;
    use crate::model::{GraphId, IdKind};

    #[test]
    fn graph_id_helper_and_locate_resolve_to_the_instance_root() {
        let (_t, store) = new_instance();
        let c = store.head().unwrap();
        let v = store.at(&c);
        let g = layout::graph_id(&v).unwrap();
        assert_eq!(g, layout::read_graph(&v).unwrap().graph_id().unwrap());
        let loc = layout::locate(&v, &g.to_any()).unwrap().unwrap();
        assert_eq!(loc.folder, RepoPath::root());
        assert_eq!(loc.record_path, rp("graph.toml"));
        assert_eq!(loc.id, g.to_any());
        assert_eq!(store.locate(&c, &g.to_any()).unwrap(), Some(loc));
    }

    #[test]
    fn locate_of_another_instances_graph_id_is_none() {
        let (_t, store) = new_instance();
        let c = store.head().unwrap();
        let v = store.at(&c);
        assert_eq!(layout::locate(&v, &GraphId::new().to_any()).unwrap(), None);
    }

    #[test]
    fn corrupt_instance_id_is_reported() {
        let (_t, store) = new_instance();
        let c = store.head().unwrap();
        let mut rec: GraphRecord = layout::read_graph(&store.at(&c)).unwrap();
        rec.instance_id = "not-a-ulid".into();
        let mut e = EditSet::default();
        e.put(rp("graph.toml"), toml_bytes(&rec));
        let c = commit_edits(&store, &e, "corrupt instance id");
        let v = store.at(&c);
        match layout::graph_id(&v) {
            Err(StoreError::Corrupt { path, .. }) => assert_eq!(path, "graph.toml"),
            other => panic!("expected Corrupt, got {other:?}"),
        }
        let any_gr = GraphId::new().to_any();
        assert_eq!(any_gr.kind(), IdKind::Graph);
        assert!(layout::locate(&v, &any_gr).is_err());
    }
}

mod targeted_lookup {
    use super::*;
    use crate::model::operation::OperationRecord;
    use crate::ports::store::{DirEntry, ObjectLocation};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn operation(id: &OpId) -> OperationRecord {
        toml::from_str(&format!("schema = 1\nid = '{id}'\nrev = 1\nkind = 'bookkeeping'\nsummary = 'operation'\nstate = 'committed'\nadmitted_at = '2026-03-09T10:00:00Z'\n[requester]\n")).unwrap()
    }

    struct CountStore<'a> {
        inner: &'a GitStore,
        blobs: AtomicUsize,
        dirs: AtomicUsize,
    }

    impl Store for CountStore<'_> {
        fn head(&self) -> Result<CommitId, StoreError> {
            self.inner.head()
        }
        fn read_file(&self, at: &CommitId, path: &RepoPath) -> Result<Option<Vec<u8>>, StoreError> {
            let bytes = self.inner.read_file(at, path)?;
            if bytes.is_some() {
                self.blobs.fetch_add(1, Ordering::Relaxed);
            }
            Ok(bytes)
        }
        fn blob_hash(
            &self,
            at: &CommitId,
            path: &RepoPath,
        ) -> Result<Option<crate::model::BlobHash>, StoreError> {
            self.inner.blob_hash(at, path)
        }
        fn list_dir(&self, at: &CommitId, path: &RepoPath) -> Result<Vec<DirEntry>, StoreError> {
            self.dirs.fetch_add(1, Ordering::Relaxed);
            self.inner.list_dir(at, path)
        }
        fn locate(&self, at: &CommitId, id: &AnyId) -> Result<Option<ObjectLocation>, StoreError> {
            layout::scan_locate(
                &CommitView {
                    store: self,
                    at: at.clone(),
                },
                id,
            )
        }
    }

    #[test]
    fn targeted_lookup_fresh_overlay_write_does_not_read_unrelated_operation_blobs() {
        let (_tmp, store) = new_instance();
        let mut edits = EditSet::default();
        for _ in 0..100 {
            let op = OpId::new();
            edits.put(
                rp(&format!("operations/2026-03/{op}.toml")),
                toml_bytes(&operation(&op)),
            );
        }
        let head = commit_edits(&store, &edits, "valid unrelated history");
        let counted = CountStore {
            inner: &store,
            blobs: AtomicUsize::new(0),
            dirs: AtomicUsize::new(0),
        };
        let mut overlay = Overlay::new(&counted, head);
        let mut fresh = operation(&OpId::new());
        overlay
            .put_record(
                layout::operation_record(fresh.admitted_at, &fresh.id),
                &mut fresh,
            )
            .unwrap();
        assert_eq!(fresh.rev, 1);
        assert_eq!(
            counted.blobs.load(Ordering::Relaxed),
            0,
            "new-record collision checks must not read unrelated history"
        );
        assert_eq!(
            counted.dirs.load(Ordering::Relaxed),
            2,
            "only the two month roots need enumeration"
        );
    }

    #[test]
    fn targeted_lookup_unrelated_corruption_does_not_block_fresh_overlay_write() {
        let (_tmp, store) = new_instance();
        let old_op = OpId::new();
        let old_rq = RequestId::new();
        let old_tr = TranscriptId::new();
        let old_act = ActionId::new();
        let broken = [
            (
                old_op.to_any(),
                rp(&format!("operations/2026-03/{old_op}.toml")),
                OpId::new().to_any(),
            ),
            (
                old_rq.to_any(),
                rp(&format!("requests/{old_rq}.toml")),
                RequestId::new().to_any(),
            ),
            (
                old_tr.to_any(),
                layout::transcript_record(&SeatId::new(), &old_tr),
                TranscriptId::new().to_any(),
            ),
            (
                old_act.to_any(),
                rp(&format!("actions/2026-03/{old_act}.toml")),
                ActionId::new().to_any(),
            ),
        ];
        let mut edits = EditSet::default();
        for (_, path, _) in &broken {
            edits.put(path.clone(), b"schema = 1\nbroken = [".to_vec());
        }
        let head = commit_edits(&store, &edits, "unrelated corrupt history");
        let mut overlay = Overlay::new(&store, head.clone());
        let mut fresh = operation(&OpId::new());
        let new_path = layout::operation_record(fresh.admitted_at, &fresh.id);
        overlay
            .put_record(new_path.clone(), &mut fresh)
            .expect("unrelated old operation must not block a fresh mutation record");
        assert_eq!(
            overlay
                .read_record::<OperationRecord>(&new_path)
                .unwrap()
                .unwrap()
                .rev,
            1
        );
        let view = store.at(&head);
        for (id, path, absent) in &broken {
            assert_eq!(layout::locate(&view, absent).unwrap(), None);
            assert!(
                matches!(layout::locate(&view, id), Err(StoreError::Corrupt { path: actual, .. }) if actual == path.as_str())
            );
        }
        assert!(layout::list_operations(&view).is_err());
        assert!(layout::list_requests(&view).is_err());
        assert!(layout::list_transcripts(&view).is_err());
        assert!(layout::list_actions(&view).is_err());
    }

    #[test]
    fn targeted_lookup_rejects_candidate_with_different_record_id() {
        let (_tmp, store) = new_instance();
        let requested = OpId::new();
        let other = operation(&OpId::new());
        let mut edits = EditSet::default();
        let path = layout::operation_record(other.admitted_at, &requested);
        edits.put(path.clone(), toml_bytes(&other));
        let head = commit_edits(&store, &edits, "wrong ID under requested filename");
        let err = layout::locate(&store.at(&head), &requested.to_any())
            .expect_err("a candidate with a mismatched record ID is corrupt, not missing");
        assert!(
            matches!(err, StoreError::Corrupt { path: actual, reason } if actual == path.as_str() && reason.contains(requested.as_str()) && reason.contains(other.id.as_str()))
        );
    }
}

mod instruction_source {
    use super::*;
    use crate::store::instruction_source::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    struct Fx {
        _t: tempfile::TempDir,
        store: GitStore,
        head: CommitId,
        alpha: TeamspaceRecord,
        gone: TeamspaceRecord,
        a1: SeatRecord,
        old: SeatRecord,
        a1_dir: RepoPath,
    }

    /// alpha: live a1, a2, retired old; beta: live b1; retired teamspace gone with seat g1.
    fn fixture() -> Fx {
        let (t, store) = new_instance();
        let mut e = EditSet::default();
        let put_ts = |e: &mut EditSet, slug: &str, name: &str, lc: Lifecycle| {
            let mut ts = teamspace(name);
            ts.lifecycle = lc;
            let dir = layout::teamspace_dir(slug);
            e.put(layout::teamspace_record(&dir), toml_bytes(&ts));
            (ts, dir)
        };
        let put_seat =
            |e: &mut EditSet, dir: &RepoPath, ts: &TeamspaceRecord, name: &str, lc: Lifecycle| {
                let mut s = seat(name, &ts.id);
                s.lifecycle = lc;
                let sd = layout::seat_dir(dir, name);
                e.put(layout::seat_record(&sd), toml_bytes(&s));
                (s, sd)
            };
        let (alpha, ad) = put_ts(&mut e, "alpha", "alpha", Lifecycle::Active);
        let (beta, bd) = put_ts(&mut e, "beta", "beta", Lifecycle::Dormant);
        let (gone, gd) = put_ts(&mut e, "gone", "gone", Lifecycle::Retired);
        let (a1, a1_dir) = put_seat(&mut e, &ad, &alpha, "a1", Lifecycle::Active);
        put_seat(&mut e, &ad, &alpha, "a2", Lifecycle::Dormant);
        let (old, _) = put_seat(&mut e, &ad, &alpha, "old", Lifecycle::Retired);
        put_seat(&mut e, &bd, &beta, "b1", Lifecycle::Active);
        put_seat(&mut e, &gd, &gone, "g1", Lifecycle::Active);
        let head = commit_edits(&store, &e, "fixture");
        Fx {
            _t: t,
            store,
            head,
            alpha,
            gone,
            a1,
            old,
            a1_dir,
        }
    }

    #[test]
    fn parse_words_shapes() {
        let r = parse_words(&words("global rules/x.md"), true).unwrap();
        assert_eq!(
            r,
            InstructionRef {
                scope: ScopeKind::Global,
                target: None,
                file: Some(InstructionFile::Rule("x".into()))
            }
        );
        let r = parse_words(&words("teamspace alpha rules/x.md"), true).unwrap();
        assert_eq!(
            (r.scope, r.target.as_deref()),
            (ScopeKind::Teamspace, Some("alpha"))
        );
        let r = parse_words(&words("seat a1 AGENTS.md"), true).unwrap();
        assert_eq!(r.file, Some(InstructionFile::AgentsMd));
        let r = parse_words(&words("seat a1"), false).unwrap();
        assert_eq!((r.target.as_deref(), r.file), (Some("a1"), None));
        let r = parse_words(&words("global"), false).unwrap();
        assert_eq!((r.scope, r.file), (ScopeKind::Global, None));
        for (w, req) in [
            ("seat a1", true),
            ("global", true),
            ("global foo rules/x.md", true),
            ("bogus x", true),
            ("seat", false),
            ("seat a1 AGENTS.md extra", true),
            ("", true),
        ] {
            assert!(
                matches!(parse_words(&words(w), req), Err(InstructionError::Usage(_))),
                "{w:?}"
            );
        }
    }

    #[test]
    fn file_names_and_allowed_files() {
        for w in [
            "rules/Code-Style.md",
            "rules/a/b.md",
            "rules/.x.md",
            "rules/x.txt",
            "rules/.md",
        ] {
            assert!(
                matches!(
                    InstructionFile::parse(ScopeKind::Seat, w),
                    Err(InstructionError::BadName(_))
                ),
                "{w}"
            );
        }
        assert!(matches!(
            InstructionFile::parse(ScopeKind::Global, "AGENTS.md"),
            Err(InstructionError::NotAllowed { .. })
        ));
        assert!(matches!(
            InstructionFile::parse(ScopeKind::Teamspace, "AGENTS.md"),
            Err(InstructionError::NotAllowed { .. })
        ));
        assert!(matches!(
            InstructionFile::parse(ScopeKind::Seat, "notes.md"),
            Err(InstructionError::NotAllowed { .. })
        ));
        assert_eq!(
            InstructionFile::parse(ScopeKind::Seat, "AGENTS.md").unwrap(),
            InstructionFile::AgentsMd
        );
        let ok = InstructionFile::parse(ScopeKind::Global, "rules/a_b-9.md").unwrap();
        assert_eq!(ok.rel(), "rules/a_b-9.md");
        // Distinct errors: unknown and retired targets are other variants again.
        let fx = fixture();
        let v = fx.store.at(&fx.head);
        let unknown = resolve_scope(&v, ScopeKind::Seat, Some("nope")).unwrap_err();
        let retired = resolve_scope(&v, ScopeKind::Seat, Some("old")).unwrap_err();
        assert!(matches!(unknown, InstructionError::UnknownTarget { .. }));
        assert!(matches!(retired, InstructionError::Retired { .. }));
    }

    #[test]
    fn resolve_targets() {
        let fx = fixture();
        let v = fx.store.at(&fx.head);
        assert_eq!(
            resolve_scope(&v, ScopeKind::Global, None).unwrap(),
            InstructionScope::Global
        );
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Global, Some("x")),
            Err(InstructionError::Usage(_))
        ));
        assert_eq!(
            resolve_scope(&v, ScopeKind::Teamspace, Some("alpha")).unwrap(),
            InstructionScope::Teamspace(fx.alpha.id.clone())
        );
        assert_eq!(
            resolve_scope(&v, ScopeKind::Teamspace, Some(fx.alpha.id.as_str())).unwrap(),
            InstructionScope::Teamspace(fx.alpha.id.clone())
        );
        assert_eq!(
            resolve_scope(&v, ScopeKind::Seat, Some("a1")).unwrap(),
            InstructionScope::Seat(fx.a1.id.clone())
        );
        assert_eq!(
            resolve_scope(&v, ScopeKind::Seat, Some(fx.a1.id.as_str())).unwrap(),
            InstructionScope::Seat(fx.a1.id.clone())
        );
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Seat, Some("nope")),
            Err(InstructionError::UnknownTarget { .. })
        ));
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Seat, Some(SeatId::new().as_str())),
            Err(InstructionError::UnknownTarget { .. })
        ));
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Seat, Some("old")),
            Err(InstructionError::Retired { .. })
        ));
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Seat, Some(fx.old.id.as_str())),
            Err(InstructionError::Retired { .. })
        ));
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Teamspace, Some("gone")),
            Err(InstructionError::Retired { .. })
        ));
        assert!(matches!(
            resolve_scope(&v, ScopeKind::Teamspace, Some(fx.gone.id.as_str())),
            Err(InstructionError::Retired { .. })
        ));
    }

    #[test]
    fn ambiguous_live_name_lists_ids() {
        let fx = fixture();
        // A second live seat named a1 in beta.
        let beta =
            resolve_scope(&fx.store.at(&fx.head), ScopeKind::Teamspace, Some("beta")).unwrap();
        let InstructionScope::Teamspace(beta_id) = beta else {
            panic!()
        };
        let dup = seat("a1", &beta_id);
        let mut e = EditSet::default();
        e.put(
            layout::seat_record(&layout::seat_dir(&layout::teamspace_dir("beta"), "dup")),
            toml_bytes(&dup),
        );
        let c = commit_edits(&fx.store, &e, "dup");
        let err = resolve_scope(&fx.store.at(&c), ScopeKind::Seat, Some("a1")).unwrap_err();
        match err {
            InstructionError::Ambiguous(m) => {
                assert!(
                    m.contains(fx.a1.id.as_str()) && m.contains(dup.id.as_str()),
                    "{m}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn paths_and_object_ids() {
        let fx = fixture();
        let v = fx.store.at(&fx.head);
        let rule = InstructionFile::Rule("x".into());
        let g = InstructionTarget {
            scope: InstructionScope::Global,
            file: rule.clone(),
        };
        assert_eq!(path(&v, &g).unwrap(), rp("rules/x.md"));
        assert_eq!(
            g.scope.object_id(&v).unwrap(),
            layout::graph_id(&v).unwrap().to_any()
        );
        let t = InstructionTarget {
            scope: InstructionScope::Teamspace(fx.alpha.id.clone()),
            file: rule,
        };
        assert_eq!(path(&v, &t).unwrap(), rp("teamspaces/alpha/rules/x.md"));
        assert_eq!(t.scope.object_id(&v).unwrap(), fx.alpha.id.to_any());
        let s = InstructionTarget {
            scope: InstructionScope::Seat(fx.a1.id.clone()),
            file: InstructionFile::AgentsMd,
        };
        assert_eq!(path(&v, &s).unwrap(), fx.a1_dir.join("AGENTS.md").unwrap());
        let missing = InstructionScope::Seat(SeatId::new());
        assert!(matches!(
            scope_folder(&v, &missing),
            Err(InstructionError::UnknownTarget { .. })
        ));
    }

    #[test]
    fn affected_seats_per_scope() {
        let fx = fixture();
        let v = fx.store.at(&fx.head);
        let names = |s: &InstructionScope| -> Vec<String> {
            affected_seats(&v, s)
                .unwrap()
                .into_iter()
                .map(|a| a.name)
                .collect()
        };
        assert_eq!(names(&InstructionScope::Global), ["a1", "a2", "b1"]);
        assert_eq!(
            names(&InstructionScope::Teamspace(fx.alpha.id.clone())),
            ["a1", "a2"]
        );
        assert_eq!(names(&InstructionScope::Seat(fx.a1.id.clone())), ["a1"]);
        let a = affected_seats(&v, &InstructionScope::Seat(fx.a1.id.clone())).unwrap();
        assert_eq!(a[0].id, fx.a1.id);
    }

    #[test]
    fn classify_paths() {
        for f in [FolderKind::Seat, FolderKind::Teamspace, FolderKind::Root] {
            for rel in [
                "AGENTS.md",
                "rules/x.md",
                "rules/Code-Style.md",
                "rules/a/b.md",
            ] {
                assert_eq!(classify(f, rel), PathClass::Instruction, "{rel}");
                assert!(is_instruction_source(f, rel));
            }
        }
        for rel in [
            "seat.toml",
            "clones/c/clone.toml",
            "teamspace.toml",
            "graph.toml",
            "template.toml",
        ] {
            assert_eq!(classify(FolderKind::Seat, rel), PathClass::Record, "{rel}");
        }
        for f in [FolderKind::Seat, FolderKind::Clone] {
            for rel in ["notes/n.md", "summaries/tr-0-5.md"] {
                assert_eq!(classify(f, rel), PathClass::Data, "{rel}");
                assert!(!is_instruction_source(f, rel));
            }
            for rel in [".gitkeep", "rules/.gitkeep", "notes/.x"] {
                assert_eq!(classify(f, rel), PathClass::Ignored, "{rel}");
            }
        }
        assert_eq!(classify(FolderKind::Clone, "clone.toml"), PathClass::Record);
        // A clone's rules/ or AGENTS.md is plain data: instructions live on seats.
        assert_eq!(classify(FolderKind::Clone, "AGENTS.md"), PathClass::Data);
        assert_eq!(layout::RECORD_FILES.len(), 5);
    }

    #[test]
    fn fresh_instance_gitkeep_is_ignored() {
        let (_t, store) = new_instance();
        let v = store.at(&store.head().unwrap());
        assert!(v.read_file(&rp("rules/.gitkeep")).unwrap().is_some());
        assert!(
            list_files(&v, &InstructionScope::Global)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            classify(FolderKind::Root, "rules/.gitkeep"),
            PathClass::Ignored
        );
    }

    #[test]
    fn list_files_reports_bad_names() {
        let fx = fixture();
        let mut e = EditSet::default();
        for f in [
            "rules/ok.md",
            "rules/Bad.md",
            "rules/n/x.md",
            "rules/.keep",
            "AGENTS.md",
        ] {
            e.put(fx.a1_dir.join(f).unwrap(), b"x\n".to_vec());
        }
        e.put(fx.a1_dir.join("notes/n.md").unwrap(), b"data".to_vec());
        let c = commit_edits(&fx.store, &e, "files");
        let v = fx.store.at(&c);
        let listed = list_files(&v, &InstructionScope::Seat(fx.a1.id.clone())).unwrap();
        let rels: Vec<&str> = listed.iter().map(|l| l.rel.as_str()).collect();
        assert_eq!(
            rels,
            ["AGENTS.md", "rules/Bad.md", "rules/n/x.md", "rules/ok.md"]
        );
        let ok: Vec<bool> = listed.iter().map(|l| l.name.is_ok()).collect();
        assert_eq!(ok, [true, false, false, true]);
        assert_eq!(listed[3].name, Ok(InstructionFile::Rule("ok".into())));
        assert_eq!(listed[3].path, fx.a1_dir.join("rules/ok.md").unwrap());
        assert!(
            listed[1]
                .name
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("rules/Bad.md")
        );
        // Same checker for a scope with no AGENTS.md.
        assert!(check_name(ScopeKind::Teamspace, "AGENTS.md").is_err());
        assert!(check_name(ScopeKind::Seat, "AGENTS.md").is_ok());
    }

    #[test]
    fn content_clause() {
        assert_eq!(check_content(b"a\tb\nc\r\nd"), Ok("a\tb\nc\r\nd"));
        assert_eq!(check_content(b"\r\n"), Ok("\r\n"));
        assert_eq!(check_content("héllo ✓".as_bytes()), Ok("héllo ✓"));
        let reason = |b: &[u8]| check_content(b).unwrap_err().reason;
        assert_eq!(reason(b"\x1b[31m"), "control character U+001B at line 1");
        assert_eq!(reason(b"a\rb"), "bare carriage return (U+000D) at line 1");
        assert_eq!(reason(b"a\r"), "bare carriage return (U+000D) at line 1");
        assert_eq!(
            reason("x\n\u{0085}".as_bytes()),
            "control character U+0085 at line 2"
        );
        assert_eq!(reason(b"\x7f"), "control character U+007F at line 1");
        assert_eq!(reason(b"\n\n\x00"), "control character U+0000 at line 3");
        assert_eq!(reason(b"ab\xff"), "not valid UTF-8 (at byte 2)");
        assert_eq!(reason(&[0xff]), "not valid UTF-8 (at byte 0)");
        for c in [
            '\u{AD}',
            '\u{61C}',
            '\u{180E}',
            '\u{200B}',
            '\u{200F}',
            '\u{202A}',
            '\u{202E}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{206F}',
            '\u{FEFF}',
            '\u{FFF9}',
            '\u{FFFB}',
            '\u{E0000}',
            '\u{E0041}',
            '\u{E007F}',
        ] {
            let text = format!("ok\n{c}");
            let r = reason(text.as_bytes());
            assert_eq!(
                r,
                format!("invisible or format character U+{:04X} at line 2", c as u32)
            );
        }
        assert!(reason("\u{E0041}".as_bytes()).contains("U+E0041"));
        // Neighbours just outside the ranges are admissible.
        for c in [
            '\u{AE}',
            '\u{2065}',
            '\u{2070}',
            '\u{FFFC}',
            '\u{E0080}',
            '\u{200A}',
            '\u{2029}',
        ] {
            let s = c.to_string();
            assert_eq!(
                check_content(s.as_bytes()),
                Ok(s.as_str()),
                "U+{:04X}",
                c as u32
            );
        }
    }

    #[test]
    fn check_content_rejects_variation_selectors_and_fillers() {
        let reason = |s: &str| check_content(s.as_bytes()).unwrap_err().reason;
        for c in [
            '\u{FE00}',
            '\u{FE0E}',
            '\u{FE0F}',
            '\u{E0100}',
            '\u{E01EF}',
            '\u{034F}',
            '\u{115F}',
            '\u{1160}',
            '\u{3164}',
            '\u{FFA0}',
            '\u{180B}',
            '\u{180C}',
            '\u{180D}',
        ] {
            let r = reason(&format!("x{c}y"));
            assert!(r.contains(&format!("U+{:04X}", c as u32)), "{r}");
            assert!(r.contains("line 1"), "{r}");
        }
        for ok in [
            "ok \u{2764}\u{FE0F}\n",
            "\u{1F44D}\u{FE0F}",
            "\u{263A}\u{FE0E}",
            "1\u{FE0F}\u{20E3}",
        ] {
            assert_eq!(check_content(ok.as_bytes()), Ok(ok), "{ok:?}");
        }
        for bad in ["1\u{FE0F}", "\u{FE0F}", "\u{2764}\u{FE0F}\u{FE0F}"] {
            assert!(reason(bad).contains("U+FE0F"), "{bad:?}");
        }
    }

    #[test]
    fn count_store_locate_cache_and_overlay_skip_unrelated_edits() {
        let (_t, store) = new_instance();
        let ts = teamspace("alpha");
        let ts_dir = layout::teamspace_dir("alpha");
        let st1 = seat("one", &ts.id);
        let st2 = seat("two", &ts.id);
        let st1_dir = layout::seat_dir(&ts_dir, "one");
        let st2_dir = layout::seat_dir(&ts_dir, "two");
        let mut e = EditSet::default();
        e.put(
            layout::graph_toml(),
            b"schema = 1\ninstance_id = \"gr_1\"\n".to_vec(),
        );
        e.put(layout::teamspace_record(&ts_dir), toml_bytes(&ts));
        e.put(layout::seat_record(&st1_dir), toml_bytes(&st1));
        e.put(layout::seat_record(&st2_dir), toml_bytes(&st2));
        let head = commit_edits(&store, &e, "seed");

        // First locate populates cache for all seats at `head`.
        assert_eq!(
            store
                .locate(&head, &st1.id.to_any())
                .unwrap()
                .unwrap()
                .folder,
            st1_dir
        );
        assert_eq!(
            store
                .locate(&head, &st2.id.to_any())
                .unwrap()
                .unwrap()
                .folder,
            st2_dir
        );

        // Overlay with an instruction edit skips seat scan and uses base.locate.
        let mut ov = Overlay::new(&store, head.clone());
        ov.put_file(st1_dir.join("AGENTS.md").unwrap(), b"hello".to_vec());
        assert_eq!(
            ov.locate(&st1.id.to_any()).unwrap().unwrap().folder,
            st1_dir
        );
        assert_eq!(
            ov.locate(&crate::model::MemberId::new().to_any()).unwrap(),
            None
        );

        // Overlay list_dir handles deletes in subdirectories accurately.
        ov.delete_file(&layout::seat_record(&st2_dir));
        let seats_entries = ov.list_dir(&ts_dir.join("seats").unwrap()).unwrap();
        let names: Vec<_> = seats_entries.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["one"]);
    }
}
