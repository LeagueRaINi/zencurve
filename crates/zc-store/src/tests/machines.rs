//! Machine profiles (I11).

use super::*;

/// The five "which profile a boot gets" cases, each against one stored profile.
#[test]
fn a_boot_gets_the_profile_the_contract_names() {
    let stored_ppin = identity("uuid-a", "ppin:0xa");
    let stored_cppc = identity("uuid-a", "cppc:166,161");
    let other_board = identity("uuid-b", "ppin:0xa");
    let cases: [(
        &str,
        &MachineIdentity,
        MachineIdentity,
        fn(MachineMatch, MachineId) -> bool,
    ); 5] = [
        (
            "1 board and serial match",
            &stored_ppin,
            identity("uuid-a", "ppin:0xa"),
            |m, a| m == MachineMatch::Known(a),
        ),
        (
            "2 another board",
            &stored_ppin,
            other_board,
            |m, a| matches!(m, MachineMatch::Created(n) if n != a),
        ),
        (
            "3 no serial, equal ratings",
            &stored_cppc,
            identity("uuid-a", "cppc:166,161"),
            |m, a| m == MachineMatch::Known(a),
        ),
        (
            "4 serial differs",
            &stored_ppin,
            identity("uuid-a", "ppin:0xb"),
            |m, a| matches!(m, MachineMatch::Created(n) if n != a),
        ),
        (
            "5 no serial, ratings differ",
            &stored_cppc,
            identity("uuid-a", "cppc:166,158"),
            |m, a| m == MachineMatch::Undecided(a),
        ),
    ];
    for (case, stored, current, expect) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(&dir);
        let a = machine(&mut store, stored);
        let got = store.identify(&current, UnixMillis(900)).unwrap();
        assert!(expect(got, a), "{case}: {got:?}");
        let listed = store.machines().unwrap();
        assert_eq!(
            listed.len(),
            if matches!(got, MachineMatch::Created(_)) {
                2
            } else {
                1
            },
            "{case}"
        );
        if !matches!(got, MachineMatch::Created(_)) {
            assert_eq!(
                listed[0].last_seen_at,
                UnixMillis(900),
                "{case}: last_seen touched"
            );
        }
    }
}

/// The owner's two answers to an undecided CPU: "same" records the new ratings in the
/// profile (key kept, next boot matches), "new" forks a profile whose history starts empty.
#[test]
fn undecided_answers_keep_or_fork_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let t = tuner();
    let a = machine(&mut store, &identity("uuid-a", "cppc:166,161"));
    session_on(&mut store, &t, a);
    let key = store.machine(a).unwrap().unwrap().key;

    let changed = identity("uuid-a", "cppc:166,158");
    assert!(matches!(
        store.answer_undecided(
            a,
            &identity("uuid-a", "cppc:166,161"),
            CpuAnswer::Same,
            UnixMillis(1)
        ),
        Err(StoreError::NotUndecided(_))
    ));
    assert_eq!(
        store
            .answer_undecided(a, &changed, CpuAnswer::Same, UnixMillis(2))
            .unwrap(),
        a
    );
    assert_eq!(
        store.identify(&changed, UnixMillis(3)).unwrap(),
        MachineMatch::Known(a)
    );
    assert_eq!(store.machine(a).unwrap().unwrap().key, key);

    let replaced = identity("uuid-a", "cppc:150,150");
    assert_eq!(
        store.identify(&replaced, UnixMillis(4)).unwrap(),
        MachineMatch::Undecided(a)
    );
    let b = store
        .answer_undecided(a, &replaced, CpuAnswer::New, UnixMillis(5))
        .unwrap();
    assert_ne!(b, a);
    assert!(
        store.resumable_session(b).unwrap().is_none(),
        "nothing carried over"
    );
    assert!(
        store.resumable_session(a).unwrap().is_some(),
        "a's session stays a's"
    );
    assert_eq!(
        store.identify(&replaced, UnixMillis(6)).unwrap(),
        MachineMatch::Known(b)
    );
}

/// I11 at the store boundary: another machine's session is never "the session to
/// resume", and its pending test is never this machine's; each machine has its own slot.
#[test]
fn another_machines_session_and_pending_test_are_never_handed_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = tuner();
    let a = machine(&mut store, &identity("uuid-a", "ppin:0xa"));
    let b = machine(&mut store, &identity("uuid-b", "ppin:0xb"));
    let sa = session_on(&mut store, &t, a);
    let req = request(&mut t);
    store
        .begin_test(sa, &req, &BootId("boot-a".into()), UnixMillis(2_000))
        .unwrap();

    assert!(store.resumable_session(b).unwrap().is_none());
    assert!(store.pending(b).unwrap().is_none());
    assert!(store.pending_raw(b).unwrap().is_none());
    assert_eq!(store.resumable_session(a).unwrap().map(|s| s.id), Some(sa));
    assert_eq!(store.pending(a).unwrap().map(|p| p.session), Some(sa));

    // B works alongside A's untouched pending test.
    let mut tb = tuner();
    let sb = session_on(&mut store, &tb, b);
    let rb = request(&mut tb);
    store
        .begin_test(sb, &rb, &BootId("boot-b".into()), UnixMillis(3_000))
        .unwrap();
    assert_eq!(store.pending(b).unwrap().map(|p| p.session), Some(sb));
    assert_eq!(store.pending(a).unwrap().map(|p| p.session), Some(sa));

    // A finished session is history, not something to resume.
    store
        .set_status(sa, SessionStatus::Completed, None, UnixMillis(4_000))
        .unwrap();
    assert!(store.resumable_session(a).unwrap().is_none());
    assert_eq!(store.sessions(Some(a)).unwrap().len(), 1);
    assert_eq!(store.sessions(None).unwrap().len(), 2);
}

/// Totals come from the machine's own sessions and test log, nothing else.
#[test]
fn machine_totals_count_only_their_own_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let a = machine(&mut store, &identity("uuid-a", "ppin:0xa"));
    let b = machine(&mut store, &identity("uuid-b", "ppin:0xb"));
    for (m, done) in [(a, true), (a, false), (b, false)] {
        let mut t = tuner();
        let sid = session_on(&mut store, &t, m);
        // Two passes of 30 s, then a crash recovered after a reboot.
        for start in [10_000, 50_000] {
            let req = request(&mut t);
            store
                .begin_test(sid, &req, &BootId("b".into()), UnixMillis(start))
                .unwrap();
            let narrative = t.record(&pass_report(req.id)).narrative;
            store
                .finish_test(
                    sid,
                    &pass_report(req.id),
                    &t.snapshot(),
                    &narrative,
                    None,
                    UnixMillis(start + 30_000),
                )
                .unwrap();
        }
        let req = request(&mut t);
        store
            .begin_test(sid, &req, &BootId("b".into()), UnixMillis(90_000))
            .unwrap();
        let evidence = CrashEvidence {
            pending: req.clone(),
            pending_boot: BootId("b".into()),
            pending_started: UnixMillis(90_000),
            rebooted: true,
            mce: Vec::new(),
            kernel_errors: Vec::new(),
            cold_cycle: None,
        };
        let outcome = t.recover(&evidence);
        store
            .finish_recovery(
                sid,
                &evidence,
                &t.snapshot(),
                &outcome,
                None,
                UnixMillis(200_000),
            )
            .unwrap();
        if done {
            store
                .set_status(sid, SessionStatus::Completed, None, UnixMillis(300_000))
                .unwrap();
        }
    }
    let ma = store.machine(a).unwrap().unwrap();
    assert_eq!(
        (
            ma.sessions,
            ma.last_completed_session,
            ma.tests,
            ma.tested_s,
            ma.crashes
        ),
        (2, Some(SessionId(1)), 6, 120, 2)
    );
    let mb = store.machine(b).unwrap().unwrap();
    assert_eq!(
        (
            mb.sessions,
            mb.last_completed_session,
            mb.tests,
            mb.tested_s,
            mb.crashes
        ),
        (1, None, 3, 60, 1)
    );
    assert_eq!(ma.label, "ASUS PRIME B650M-K · Ryzen 7 7700X");
    // Open endpoints: the raw ids never appear in what the daemon serialises.
    let json = serde_json::to_string(&store.machines().unwrap()).unwrap();
    assert!(!json.contains("uuid-a") && !json.contains("0xa"), "{json}");
}

/// A completed session's results stay readable after its snapshot no longer loads (a
/// version bump), from the stored summary and, for rows without one, from the backfill.
#[test]
fn results_survive_a_snapshot_version_bump() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir);
    let mut t = Tuner::new(
        TunerConfig {
            preflight: false,
            auto_validate: false,
            ..TunerConfig::default()
        },
        &topo(),
        -50..=30,
        BTreeMap::new(),
        None,
    )
    .unwrap();
    let sid = session(&mut store, &t);
    let profile = loop {
        match t.next() {
            Command::Run(req) => {
                store
                    .begin_test(sid, &req, &BootId("b".into()), UnixMillis(2_000))
                    .unwrap();
                let narrative = t.record(&pass_report(req.id)).narrative;
                store
                    .finish_test(
                        sid,
                        &pass_report(req.id),
                        &t.snapshot(),
                        &narrative,
                        None,
                        UnixMillis(3_000),
                    )
                    .unwrap();
            }
            Command::Complete { profile } => break profile,
            other => panic!("{other:?}"),
        }
    };
    // What the daemon does on Complete: persist the final snapshot with its narrative.
    let narrative = t.take_narrative();
    store
        .save_snapshot(sid, &t.snapshot(), &narrative, UnixMillis(3_500))
        .unwrap();
    store
        .set_status(sid, SessionStatus::Completed, None, UnixMillis(4_000))
        .unwrap();
    let expected = t.snapshot().results();
    assert!(expected.completed);
    assert_eq!(
        expected
            .cores
            .iter()
            .map(|c| (c.core, c.best.unwrap()))
            .collect::<BTreeMap<_, _>>(),
        profile
    );

    store
        .conn
        .execute(
            "UPDATE sessions SET snapshot_json = json_set(snapshot_json, '$.version', 99) WHERE id = ?1",
            [sid.0],
        )
        .unwrap();
    assert!(
        store
            .session_snapshot(sid)
            .unwrap()
            .unwrap()
            .validate()
            .is_err()
    );
    assert_eq!(
        store
            .session_results(sid)
            .unwrap()
            .unwrap()
            .results
            .as_ref(),
        Some(&expected)
    );
    let detail = store.session(sid).unwrap().unwrap();
    assert_eq!(
        (detail.snapshot, detail.results.as_ref()),
        (None, Some(&expected))
    );
    assert!(!detail.tests.is_empty());

    // A row without a stored summary (written before schema 4) is backfilled at open.
    store
        .conn
        .execute(
            "UPDATE sessions SET results_json = NULL WHERE id = ?1",
            [sid.0],
        )
        .unwrap();
    drop(store);
    let store = open(&dir);
    assert_eq!(
        store.session_results(sid).unwrap().unwrap().results,
        Some(expected)
    );
}

/// Schema 3 → 4: one profile per distinct (DMI id, CPU model), an empty id one "unknown"
/// profile per CPU model; every old row and column survives byte for byte; the pending
/// test moves to its session's machine; a boot with the same board id and CPU model claims
/// its legacy profile, an empty id is never claimed.
#[test]
fn schema_3_databases_upgrade_to_machine_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zencurve.db");
    let t = tuner();
    let snapshot = serde_json::to_string(&t.snapshot()).unwrap();
    let old_columns = "id, created_at, updated_at, status, status_reason, config_json, cpu_model, \
                       bios_version, kernel, snapshot_json, machine_id, poweroff_when_done";
    let before: Vec<String>;
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        for (v, sql) in &MIGRATIONS[..3] {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_migrations VALUES (?1, 0)", [v])
                .unwrap();
        }
        for (machine_id, cpu) in [
            ("uuid-a", CPU),
            ("uuid-a", CPU),
            ("", CPU),
            ("", "AMD Ryzen 9 9950X 16-Core Processor"),
            ("uuid-b", CPU),
        ] {
            conn.execute(
                "INSERT INTO sessions (created_at, updated_at, status, config_json, cpu_model, bios_version,
                                       kernel, snapshot_json, machine_id)
                 VALUES (1, 2, 'paused', '{}', ?1, '3854', '6.16', ?2, ?3)",
                params![cpu, snapshot, machine_id],
            )
            .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO events (id, session, at, level, core, message) VALUES (41, 2, 1, 'info', 2, 'old line');
             INSERT INTO pending_test (slot, session, test_id, request_json, boot_id, started_at)
             VALUES (1, 2, 7, '{\"torn', 'boot-x', 9);",
        )
        .unwrap();
        before = dump(
            &conn,
            &format!("SELECT {old_columns} FROM sessions ORDER BY id"),
        );
    }
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.schema_versions().unwrap(),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
    );
    assert_eq!(
        dump(
            &store.conn,
            &format!("SELECT {old_columns} FROM sessions ORDER BY id")
        ),
        before
    );
    assert_eq!(
        dump(&store.conn, "SELECT id, session, message FROM events"),
        ["41|2|old line"]
    );

    let machine_of = |s: i64| {
        store
            .sessions(None)
            .unwrap()
            .into_iter()
            .find(|x| x.id == SessionId(s))
            .unwrap()
            .machine
    };
    let (m1, m2, m3, m4, m5) = (
        machine_of(1),
        machine_of(2),
        machine_of(3),
        machine_of(4),
        machine_of(5),
    );
    assert_eq!(m1, m2);
    assert_eq!(
        [m1, m3, m4, m5]
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        4
    );
    assert_eq!(store.machines().unwrap().len(), 4);
    assert_eq!(store.pending_raw(m2).unwrap().map(|p| p.test_id), Some(7));
    assert!(
        store
            .session_results(SessionId(3))
            .unwrap()
            .unwrap()
            .results
            .is_some(),
        "backfilled"
    );

    assert_eq!(
        store
            .identify(&identity("uuid-a", "ppin:0xa"), UnixMillis(5))
            .unwrap(),
        MachineMatch::Known(m1)
    );
    assert_eq!(
        store.resumable_session(m1).unwrap().map(|s| s.id),
        Some(SessionId(2))
    );
    let mut weak = identity("", "ppin:0xc");
    weak.board.id_kind = BoardIdKind::Name;
    weak.board.id = None;
    assert!(matches!(
        store.identify(&weak, UnixMillis(6)).unwrap(),
        MachineMatch::Created(_)
    ));
    assert!(
        store.resumable_session(m3).unwrap().is_some(),
        "the unknown profile stays history"
    );
}

/// A stick from before the stock check was kept (schema 4) keeps its machine and has no
/// proof. A proof then holds for that machine as it was when it passed: after a BIOS
/// update or with another memory profile (another fingerprint) there is none, and another
/// machine never sees it.
#[test]
fn a_stock_check_holds_for_one_machine_and_one_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zencurve.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        for (v, sql) in &MIGRATIONS[..4] {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_migrations VALUES (?1, 0)", [v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO machines (key, board_vendor, board_name, board_strength, cpu_model,
                                   cpu_id_kind, identity_json, first_seen_at, last_seen_at)
             VALUES ('k1', 'ASUSTeK COMPUTER INC.', 'PRIME B650M-K', 'strong', ?1, 'ppin', ?2, 1, 1)",
            params![
                CPU,
                serde_json::to_string(&identity("uuid-a", "ppin:0xa")).unwrap()
            ],
        )
        .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.schema_versions().unwrap(),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
    );
    let a = store
        .identify(&identity("uuid-a", "ppin:0xa"), UnixMillis(5))
        .unwrap();
    assert_eq!(
        a,
        MachineMatch::Known(A),
        "the old machine is still this one"
    );
    assert_eq!(store.stock_check(A, "bios 3854").unwrap(), None);

    let check = zc_tuner::StockCheck {
        baselines: [(CoreId(0), -10), (CoreId(1), 0)].into(),
        bench: None,
    };
    store
        .set_stock_check(A, &check, "bios 3854", UnixMillis(7))
        .unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.stock_check(A, "bios 3854").unwrap(),
        Some(StockProof {
            check,
            passed_at: UnixMillis(7)
        })
    );
    assert_eq!(
        store.stock_check(A, "bios 3901").unwrap(),
        None,
        "a proof from before the BIOS update was accepted"
    );
    let b = machine(&mut store, &identity("uuid-b", "ppin:0xb"));
    assert_eq!(store.stock_check(b, "bios 3854").unwrap(), None);
    store.clear_stock_check(A).unwrap();
    assert_eq!(store.stock_check(A, "bios 3854").unwrap(), None);
}

fn dump(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let n = stmt.column_count();
    stmt.query_map([], |r| {
        Ok((0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "NULL".to_string(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Real(v) => v.to_string(),
                rusqlite::types::ValueRef::Text(v) | rusqlite::types::ValueRef::Blob(v) => {
                    String::from_utf8_lossy(v).into_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn pass_report(id: u64) -> TestReport {
    TestReport {
        test_id: id,
        verdict: Verdict::Pass,
        per_core: BTreeMap::new(),
        elapsed: Duration::from_secs(30),
        foreign_mce: Vec::new(),
        unattributed_mce: false,
        max_temp_c: None,
        bench: None,
        coverage: None,
    }
}
