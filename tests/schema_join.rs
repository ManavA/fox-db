use rusqlite::{Connection, types::Value};
use std::{fs, path::Path, process::Command};

fn fox(repo: &Path, home: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fox"))
        .current_dir(repo)
        .env("FOXDB_HOME", home)
        .env("FOXDB_CLAUDE_PROJECTS", home.join("no-import"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn rows(db: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = db.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect()).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

#[test]
fn upgrades_both_schema_histories_without_changing_memory() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(repo.path().join("example.js"), "export function example() {}\n").unwrap();
    fs::write(repo.path().join("widget.ts"), "export type Widget = string;\n").unwrap();

    for (version, main) in [
        (43, false),
        (44, false),
        (45, true),
        (45, false),
        (46, false),
        (47, false),
        (48, false),
        (49, false),
        (50, false),
        (51, false),
        (52, false),
        (53, false),
        (54, false),
    ] {
        let store = home.path().join(format!("{version}-{main}"));
        fox(repo.path(), &store, &["index", "--no-global"]);
        fox(repo.path(), &store, &["mem", "note", "Keep the existing record", "--kind", "fact"]);
        fox(repo.path(), &store, &["mem", "post", "Keep the existing handoff", "--kind", "finding"]);
        let path = store.join("fox.db");
        let db = Connection::open(&path).unwrap();
        let note = "SELECT * FROM node WHERE kind = 'memory' ORDER BY id";
        let handoff = "SELECT * FROM handoff ORDER BY id";
        let before = (rows(&db, note), rows(&db, handoff));
        assert_eq!((before.0.len(), before.1.len()), (1, 1));

        // Restore the schema of each source store while keeping the data written by the CLI.
        db.execute_batch(
            "INSERT INTO sync_cursor(peer, space, have) VALUES ('p', 1, '[]');
             DROP INDEX memory_counted; DROP INDEX memory_archived; DROP INDEX memory_writerless;
             DROP INDEX project_previous_git_dir; ALTER TABLE project DROP COLUMN previous_git_common_dir;",
        )
        .unwrap();
        if version != 53 {
            db.execute_batch("ALTER TABLE ts_file DROP COLUMN js_exports").unwrap();
        }
        if version < 52 {
            db.execute_batch(
                "DROP TABLE sync_note; DROP TABLE sync_space; DROP TABLE sync_peer; DROP TABLE sync_cursor; DROP TABLE sync_mark;
             DELETE FROM meta WHERE k GLOB 'sync_*';",
            )
            .unwrap();
        }
        if version < 50 {
            db.execute_batch(
                "DROP INDEX project_file_identity; DROP INDEX project_repo_identity;
                 DROP INDEX project_restore_key; DROP INDEX project_root;
                 DROP INDEX memory_hook_file; DROP INDEX memory_hook_error; DROP INDEX memory_hook_brief;
                 DROP TABLE dispatch_access; ALTER TABLE project DROP COLUMN restore_key;",
            )
            .unwrap();
        }
        if version < 49 {
            db.execute_batch(
                "DROP INDEX project_identity; DROP TABLE dispatch_handoff; DROP TABLE claude_import_scope;
                 ALTER TABLE project DROP COLUMN identity; ALTER TABLE project DROP COLUMN repo_identity;",
            )
            .unwrap();
        }
        let revision_exists = !rows(&db, "SELECT name FROM pragma_table_info('ts_file') WHERE name = 'parser_revision'").is_empty();
        if main {
            if !revision_exists {
                db.execute_batch(
                    "ALTER TABLE ts_file ADD COLUMN parser_revision INTEGER NOT NULL DEFAULT 0;
                     CREATE INDEX ts_file_parser_revision ON ts_file(project_id, lang, parser_revision);",
                )
                .unwrap();
            }
        } else if revision_exists && version < 51 {
            db.execute_batch("DROP INDEX ts_file_parser_revision; ALTER TABLE ts_file DROP COLUMN parser_revision;").unwrap();
        }
        let original = rows(&db, "SELECT hash FROM ts_file WHERE path = 'example.js'");
        assert_eq!(original.len(), 1);
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);

        // A reader upgrades an older schema; what an early build of this one lacks comes with a write.
        fox(repo.path(), &store, if version == 54 { &["index", "--no-global"] } else { &["status"] });
        let db = Connection::open(&path).unwrap();
        let upgraded: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
        assert_eq!(upgraded, foxdb::db::LATEST, "source schema {version}, main {main}");
        let step = |sql: &str| rows(&db, sql) == vec![vec![Value::Integer(1)]];
        assert!(step("SELECT COUNT(*) FROM pragma_table_info('ts_file') WHERE name = 'js_exports'"), "step 53 from {version}");
        assert!(
            step("SELECT COUNT(*) = 3 FROM sqlite_master WHERE name IN ('memory_counted', 'memory_archived', 'memory_writerless')"),
            "step 54 from {version}"
        );
        assert!(step("SELECT COUNT(*) = 0 FROM sync_cursor WHERE have IS NOT NULL") || version == 54, "step 54 from {version}");
        assert!(step("SELECT COUNT(*) FROM pragma_table_info('project') WHERE name = 'previous_git_common_dir'"), "step 55 from {version}");
        assert_eq!((rows(&db, note), rows(&db, handoff)), before);
        assert_eq!(
            rows(&db, "SELECT length(gid), node_id = (SELECT id FROM node WHERE kind = 'memory') FROM sync_note"),
            vec![vec![Value::Integer(32), Value::Integer(1)]]
        );
        assert_eq!(
            rows(&db, "SELECT path FROM ts_file ORDER BY path"),
            vec![vec![Value::Text("example.js".into())], vec![Value::Text("widget.ts".into())]]
        );
        assert_eq!(
            rows(&db, "SELECT hash FROM ts_file WHERE path = 'example.js'"),
            if version <= 44 || main { vec![vec![Value::Text(String::new())]] } else { original },
            "frontier step 45 for source schema {version}, main {main}",
        );
        assert_eq!(rows(&db, "PRAGMA integrity_check"), vec![vec![Value::Text("ok".into())]]);
        drop(db);

        fox(repo.path(), &store, &["index", "--no-global"]);
        assert!(fox(repo.path(), &store, &["find", "Widget", "--kind", "symbol"]).contains("widget.ts:1"));
        let db = Connection::open(&path).unwrap();
        assert_eq!((rows(&db, note), rows(&db, handoff)), before);
    }
}
