//! Checks against real databases. Run with test containers up:
//! `ZED_DB_LIVE=1 cargo test -p db_panel live -- --ignored --nocapture`

use crate::config::{ConnectionConfig, DbKind};
use crate::driver::{self, Cell, ExportFormat, Op, RowKey, Session, TableRef};
use std::sync::Arc;

fn config(kind: DbKind, port: u16) -> ConnectionConfig {
    ConnectionConfig {
        name: format!("{kind:?}"),
        kind,
        host: Some("127.0.0.1".into()),
        port: Some(port),
        user: match kind {
            DbKind::Mysql => Some("root".into()),
            DbKind::Postgres => Some("postgres".into()),
            _ => None,
        },
        password: None,
        database: Some("shop".into()),
        path: (kind == DbKind::Sqlite)
            .then(|| std::env::var("ZED_DB_SQLITE").unwrap_or_default()),
        ssh: std::env::var("ZED_DB_SSH").ok(),
        url: None,
        read_only: false,
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap()
}

async fn connect(kind: DbKind, port: u16) -> Session {
    let config = config(kind, port);
    match driver::connect(config.clone(), None).await {
        Err(error) if error.downcast_ref::<driver::PasswordRequired>().is_some() => {
            driver::connect(config, Some(std::env::var("ZED_DB_PASSWORD").unwrap_or_default()))
                .await
                .unwrap()
        }
        result => result.unwrap(),
    }
}

fn find_row(grid: &driver::Grid, column: &str, value: &str) -> Option<usize> {
    let index = grid.columns.iter().position(|c| c.name == column)?;
    grid.rows
        .iter()
        .position(|row| row[index] == Cell::Text(value.into()))
}

async fn edit_cycle(session: &Session, table: TableRef, key_column: &str, text_column: &str) {
    let (grid, key) = session.browse(&table, "", 0, 100).await.unwrap();
    println!("{}: {} rows, key {:?}, columns {:?}", table.name, grid.rows.len(), key,
        grid.columns.iter().map(|c| format!("{}:{}{}", c.name, c.type_name, if c.is_key {"*"} else {""})).collect::<Vec<_>>());
    let column = grid.columns.iter().position(|c| c.name == text_column).unwrap();
    let names: Vec<String> = grid.columns.iter().map(|c| c.name.clone()).collect();
    let key_of = |row: usize| -> Vec<(String, Cell)> {
        match &key {
            RowKey::Columns(indices) => indices.iter().map(|&i| (names[i].clone(), grid.rows[row][i].clone())).collect(),
            _ => Vec::new(),
        }
    };
    let row_id = |row: usize| grid.row_ids.get(row).cloned().flatten();
    let key_columns: Vec<String> = match &key {
        RowKey::Columns(indices) => indices.iter().map(|&i| names[i].clone()).collect(),
        _ => Vec::new(),
    };
    let old = grid.rows[0][column].clone();
    let ops = vec![
        Op::Update {
            key: key_of(0),
            row_id: row_id(0),
            set: vec![(text_column.into(), Cell::Text("изменено 'кавычки' \\ слэш".into()))],
            old: vec![(text_column.into(), old.clone())],
        },
        Op::Insert {
            values: vec![(text_column.into(), Cell::Text("новая строка".into()))],
            key_columns: key_columns.clone(),
        },
    ];
    let undo = session.apply(&table, ops).await.unwrap();
    let (after, _) = session.browse(&table, "", 0, 100).await.unwrap();
    assert_eq!(after.rows[0][column], Cell::Text("изменено 'кавычки' \\ слэш".into()));
    assert!(find_row(&after, text_column, "новая строка").is_some());
    let undo = undo.expect("undo available");
    session.apply(&table, undo).await.unwrap();
    let (reverted, _) = session.browse(&table, "", 0, 100).await.unwrap();
    assert_eq!(reverted.rows[0][column], old);
    assert!(find_row(&reverted, text_column, "новая строка").is_none());
    assert_eq!(reverted.rows.len(), grid.rows.len());
    let _ = key_column;
    println!("  edit + undo OK");
}

#[test]
#[ignore]
fn live_mysql() {
    runtime().block_on(async {
        let session = connect(DbKind::Mysql, 13306).await;
        let tables = session.tables().await.unwrap();
        println!("tables: {:?}", tables.iter().map(|t| (&t.table.name, t.is_view)).collect::<Vec<_>>());
        let customers = TableRef { group: "shop".into(), name: "customers".into() };
        edit_cycle(&session, customers.clone(), "id", "name").await;
        let (_, key) = session.browse(&TableRef { group: "shop".into(), name: "logs".into() }, "", 0, 10).await.unwrap();
        assert_eq!(key, RowKey::None);
        let grid = session.run_query("select name, balance from customers where balance > 1 order by id", None).await.unwrap();
        println!("query: {:?}", grid.rows);
        let grid = session.run_query("select count(*) n from customers", Some("shop")).await.unwrap();
        println!("query with USE: {:?}", grid.rows);
        dump_and_export(&session, tables, customers).await;
    });
}

#[test]
#[ignore]
fn live_postgres() {
    runtime().block_on(async {
        let session = connect(DbKind::Postgres, 15432).await;
        let tables = session.tables().await.unwrap();
        println!("tables: {:?}", tables.iter().map(|t| format!("{}.{}", t.table.group, t.table.name)).collect::<Vec<_>>());
        let products = TableRef { group: "public".into(), name: "products".into() };
        edit_cycle(&session, products.clone(), "id", "title").await;
        // Table without a key: edited through ctid, no undo.
        let nokey = TableRef { group: "public".into(), name: "nokey".into() };
        let (grid, key) = session.browse(&nokey, "", 0, 10).await.unwrap();
        assert_eq!(key, RowKey::RowId);
        let undo = session
            .apply(&nokey, vec![Op::Update {
                key: Vec::new(),
                row_id: grid.row_ids[0].clone(),
                set: vec![("b".into(), Cell::Text("10".into()))],
                old: vec![("b".into(), grid.rows[0][1].clone())],
            }])
            .await
            .unwrap();
        assert!(undo.is_none());
        let grid = session.run_query("select * from daily", Some("stats")).await.unwrap();
        println!("search_path query: {:?}", grid.columns.iter().map(|c| &c.name).collect::<Vec<_>>());
        let grid = session.run_query("select title, price, tags, meta, active from products order by id", None).await.unwrap();
        println!("query: {:?}", grid.rows);
        dump_and_export(&session, tables, products).await;
    });
}

#[test]
#[ignore]
fn live_sqlite() {
    runtime().block_on(async {
        let session = connect(DbKind::Sqlite, 0).await;
        let tables = session.tables().await.unwrap();
        let notes = TableRef { group: "main".into(), name: "notes".into() };
        edit_cycle(&session, notes.clone(), "id", "title").await;
        let plain = TableRef { group: "main".into(), name: "plain".into() };
        let (grid, key) = session.browse(&plain, "", 0, 10).await.unwrap();
        println!("plain: {:?} key {:?}", grid.rows, key);
        assert_eq!(key, RowKey::RowId);
        edit_cycle(&session, plain, "rowid", "k").await;
        dump_and_export(&session, tables, notes).await;
    });
}

#[test]
#[ignore]
fn live_mongo() {
    runtime().block_on(async {
        let session = connect(DbKind::Mongo, 27027).await;
        let tables = session.tables().await.unwrap();
        println!("collections: {:?}", tables.iter().map(|t| &t.table.name).collect::<Vec<_>>());
        let users = TableRef { group: "shop".into(), name: "users".into() };
        let (grid, key) = session.browse(&users, "{age: {$gt: 26}}", 0, 100).await.unwrap();
        assert_eq!(key, RowKey::MongoId);
        println!("users: {:?}", grid.columns.iter().map(|c| &c.name).collect::<Vec<_>>());
        println!("{:?}", grid.rows[0]);
        let doc = grid.docs[0].clone();
        let id = doc.get("_id").unwrap().clone();
        let mut set = mongodb::bson::Document::new();
        set.insert("age", driver::mongo_value_from_text("99", doc.get("age")));
        let mut old_set = mongodb::bson::Document::new();
        old_set.insert("age", doc.get("age").unwrap().clone());
        let undo = session
            .apply(&users, vec![
                Op::MongoUpdate { id: id.clone(), set, unset: vec![], old_set, old_unset: vec![] },
                Op::MongoInsert { doc: mongodb::bson::doc! { "name": "Zed" } },
            ])
            .await
            .unwrap()
            .unwrap();
        let grid = session.run_query("db.users.find({name: {$in: ['Zed', 'Ann']}}).sort({name: 1})", Some("shop")).await.unwrap();
        println!("after apply: {:?}", grid.rows);
        assert_eq!(grid.rows.len(), 2);
        session.apply(&users, undo).await.unwrap();
        let grid = session.run_query("db.users.countDocuments({})", Some("shop")).await.unwrap();
        assert_eq!(grid.rows[0][0], Cell::Text("3".into()));
        let grid = session.run_query("db.users.aggregate([{$group: {_id: null, avg: {$avg: '$age'}}}])", Some("shop")).await.unwrap();
        println!("aggregate: {:?}", grid.rows);
        dump_and_export(&session, tables, users).await;
    });
}

async fn dump_and_export(session: &Session, tables: Vec<driver::TableEntry>, table: TableRef) {
    let dir = std::env::temp_dir().join("zed-db-live");
    std::fs::create_dir_all(&dir).unwrap();
    let progress: driver::Progress = Arc::new(|text| println!("  progress: {text}"));
    let name = format!("{:?}", session.config.kind).to_lowercase();
    let dump = dir.join(format!("{name}-dump.txt"));
    let rows = session.dump(tables, &dump, progress.clone()).await.unwrap();
    println!("  dump: {rows} rows → {}", dump.display());
    for format in [ExportFormat::Csv, ExportFormat::Json] {
        let path = dir.join(format!("{name}-{}.{}", table.name, format.extension()));
        let rows = session.export_table(&table, "", format, &path, progress.clone()).await.unwrap();
        println!("  export {format:?}: {rows} rows → {}", path.display());
    }
}

/// `ZED_DB_SSH=host` and a Postgres on that host's 127.0.0.1:25432 with database `remote`.
#[test]
#[ignore]
fn live_ssh_tunnel() {
    runtime().block_on(async {
        let mut config = config(DbKind::Postgres, 25432);
        config.database = Some("remote".into());
        assert!(config.ssh.is_some(), "set ZED_DB_SSH");
        let password = std::env::var("ZED_DB_PASSWORD").ok();
        let session = driver::connect(config, password).await.unwrap();
        let grid = session.run_query("select * from hello", None).await.unwrap();
        println!("via ssh: {:?}", grid.rows);
        assert!(!grid.rows.is_empty());
    });
}

/// The form's "Test connection" against every container (and the tunnel when `ZED_DB_SSH` is set).
#[test]
#[ignore]
fn live_probe() {
    runtime().block_on(async {
        let password = std::env::var("ZED_DB_PASSWORD").ok();
        for (kind, port) in [(DbKind::Mysql, 13306), (DbKind::Postgres, 15432), (DbKind::Sqlite, 0), (DbKind::Mongo, 27027)] {
            let mut config = config(kind, port);
            config.ssh = None;
            println!("{kind:?}: {}", driver::probe(config, password.clone()).await.unwrap());
        }
        let mut local = config(DbKind::Postgres, 15432);
        local.ssh = None;
        let wrong = driver::probe(local, Some("wrong".into())).await;
        let wrong = wrong.unwrap_err();
        println!("wrong password: {wrong:#}");
        assert!(wrong.downcast_ref::<driver::PasswordRequired>().is_some());
        if std::env::var("ZED_DB_SSH").is_ok() {
            let mut config = config(DbKind::Postgres, 25432);
            config.database = Some("remote".into());
            println!("ssh: {}", driver::probe(config, password).await.unwrap());
        }
    });
}

#[test]
#[ignore]
fn live_schema_and_check() {
    runtime().block_on(async {
        for (kind, port, good, bad) in [
            (DbKind::Postgres, 15432, "select title, price from products where id = $1", "select titel from products"),
            (DbKind::Mysql, 13306, "select name, balance from customers where id = ?", "select nme from customers"),
        ] {
            let session = connect(kind, port).await;
            let schema = session.schema().await.unwrap();
            let names: Vec<_> = schema.tables.iter().map(|t| t.table.name.as_str()).collect();
            println!("{kind:?} schema: {names:?}");
            assert!(schema.tables.iter().any(|t| !t.columns.is_empty()));
            assert!(session.check(good).await.unwrap().is_none(), "{kind:?}: {good}");
            let error = session.check(bad).await.unwrap().expect("an error");
            println!("{kind:?} check: {} at {:?}", error.message, error.position);
        }
    });
}
