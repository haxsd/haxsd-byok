//! 迁移文件的静态门禁。
//!
//! SQLx 在构建期把 `migrations/` 的每个文件按内容做 checksum，并在运行时校验；任何对**已发布**
//! 迁移的编辑、重命名或删除都会让既有用户的库升级失败。所以这里的规则全部围绕"改动只能追加，
//! 且追加的内容本身不能破坏既有数据"：
//!
//! 1. 文件名 `<编号>_<小写下划线名>.sql`，编号从 1 起严格连续；
//! 2. 新迁移加 `NOT NULL` 列必须给 `DEFAULT`——既有行没有值可填时 SQLite 会直接拒绝；
//! 3. `DROP TABLE` 只允许出现在显式声明 `-- rebuild-ok` 的表重建迁移里，并且该表必须完成
//!    「建 `<t>_new` → 拷数据 → 删旧表 → 改名」四步。表重建是 SQLite 修改 CHECK 约束的唯一
//!    途径，但它也是唯一会删数据的语句，所以必须逐张表对得上；
//! 4. 历史里已经这样做的 5 个迁移按内容 SHA-256 锁定：它们不许再被编辑，也无法事后补标记。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use regex::Regex;
use sha2::{Digest, Sha256};

/// 已发布的重建式迁移，按规范化内容（`\r\n` → `\n`）的 SHA-256 锁定。
const PUBLISHED_REBUILDS: [(&str, &str); 5] = [
    (
        "0004_flatten_model_configuration.sql",
        "b1f0a3c684ba3a1484314b58f2845dbff2ba520789ae5dbd84845c9776a99089",
    ),
    (
        "0007_drop_llm_calls_model_hash_fk.sql",
        "51c6d99d94744b90d4704be54793c78c9681f4f64e8cb491eb1e0dc054810288",
    ),
    (
        "0025_llm_call_client_claude.sql",
        "366530c11bce4cd6e7529657857b8b369133c931edbb615100bd5f961eab555b",
    ),
    (
        "0028_audit_indexes_and_external_api.sql",
        "b84be991dc48f6a958ead189708add649c4dec4c7de69ae74475c299370430e8",
    ),
    (
        "0030_llm_call_client_antigravity.sql",
        "58682a4ae745258af1d4be140c3cb5ff795789e6d4d6fe69cd509189f6584adf",
    ),
];

fn migrations_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// 一条去掉注释后的语句，保留原始本体的 token 序列。
#[derive(Debug)]
struct Statement {
    /// 全小写的 token，标点（如 `(`、`)`、`,`）各自成一个 token。
    tokens: Vec<String>,
}

impl Statement {
    fn keyword_at(&self, offset: usize, word: &str) -> bool {
        self.tokens.get(offset).is_some_and(|token| token == word)
    }

    /// 第一个 `word` 的偏移，找不到则 `None`。
    fn position(&self, word: &str) -> Option<usize> {
        self.tokens.iter().position(|token| token == word)
    }

    fn contains(&self, word: &str) -> bool {
        self.position(word).is_some()
    }
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// 把 SQL 切成语句：跳过注释与字符串/引号标识符，标点单列。
///
/// 不解析语法，只保证"注释里的 `DROP TABLE` 不算语句"和"字符串里的 `;` 不切句"。
fn statements(sql: &str) -> Vec<Statement> {
    let bytes = sql.as_bytes();
    let mut result = Vec::new();
    let mut current = Statement { tokens: Vec::new() };
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index < bytes.len()
                && !(bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/'))
            {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        if byte == b'\'' || byte == b'"' || byte == b'`' || byte == b'[' {
            let closing = if byte == b'[' { b']' } else { byte };
            index += 1;
            while index < bytes.len() {
                if bytes[index] == closing {
                    // SQL 里两个连续引号是转义后的一个引号。
                    if closing != b']' && bytes.get(index + 1) == Some(&closing) {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            // 字符串内容不参与判定：统一记成一个占位 token。
            current.tokens.push("<literal>".to_owned());
            continue;
        }
        if byte == b';' {
            if !current.tokens.is_empty() {
                result.push(std::mem::replace(
                    &mut current,
                    Statement { tokens: Vec::new() },
                ));
            }
            index += 1;
            continue;
        }
        if is_identifier_start(byte) {
            let start = index;
            index += 1;
            while index < bytes.len() && is_identifier_start(bytes[index]) {
                index += 1;
            }
            current.tokens.push(sql[start..index].to_ascii_lowercase());
            continue;
        }
        if !byte.is_ascii_whitespace() {
            current.tokens.push((byte as char).to_string());
        }
        index += 1;
    }
    if !current.tokens.is_empty() {
        result.push(current);
    }
    result
}

/// 一条 `DROP TABLE [IF EXISTS] <t>` 删的是哪张表。
fn dropped_table(statement: &Statement) -> Option<&str> {
    if !statement.keyword_at(0, "drop") || !statement.keyword_at(1, "table") {
        return None;
    }
    let mut offset = 2;
    if statement.keyword_at(offset, "if") && statement.keyword_at(offset + 1, "exists") {
        offset += 2;
    }
    statement.tokens.get(offset).map(String::as_str)
}

/// 表 `table` 是否完成了完整重建四步。
fn has_rebuild(statements: &[Statement], table: &str) -> bool {
    let shadow = format!("{table}_new");
    let creates = statements.iter().any(|statement| {
        statement.keyword_at(0, "create")
            && statement.keyword_at(1, "table")
            && statement.tokens.get(2).is_some_and(|name| *name == shadow)
    });
    let copies = statements.iter().any(|statement| {
        statement.keyword_at(0, "insert")
            && statement.keyword_at(1, "into")
            && statement.tokens.get(2).is_some_and(|name| *name == shadow)
            && statement.contains("from")
            && statement.tokens.iter().any(|token| token == table)
    });
    let drops = statements
        .iter()
        .any(|statement| dropped_table(statement) == Some(table));
    let renames = statements.iter().any(|statement| {
        statement.keyword_at(0, "alter")
            && statement.keyword_at(1, "table")
            && statement.tokens.get(2).is_some_and(|name| *name == shadow)
            && statement.position("rename").is_some_and(|at| {
                statement.keyword_at(at + 1, "to")
                    && statement
                        .tokens
                        .get(at + 2)
                        .is_some_and(|name| name == table)
            })
    });
    creates && copies && drops && renames
}

/// 迁移内容必须满足的规则；返回 `Err` 时消息直接指向要改的那条语句。
fn check_sql(name: &str, sql: &str) -> Result<(), String> {
    let statements = statements(&normalize(sql));
    let rebuild_marked = normalize(sql)
        .lines()
        .any(|line| line.trim_start().starts_with("--") && line.contains("rebuild-ok"));
    for statement in &statements {
        let tokens = &statement.tokens;
        // ALTER TABLE <t> ADD [COLUMN] <c> <type> NOT NULL ...
        if statement.keyword_at(0, "alter") && statement.keyword_at(1, "table") {
            if let Some(add) = statement.position("add") {
                if statement.keyword_at(add + 1, "column") || statement.keyword_at(add + 1, "not") {
                    let column = if statement.keyword_at(add + 1, "column") {
                        add + 2
                    } else {
                        add + 1
                    };
                    let value_type = column + 1;
                    let tail = tokens.get(value_type..).unwrap_or_default();
                    let not_null = tail
                        .windows(2)
                        .any(|pair| pair[0] == "not" && pair[1] == "null");
                    if not_null && !tail.iter().any(|token| token == "default") {
                        return Err(format!(
                            "{name}: 新增 NOT NULL 列 {:?} 必须带 DEFAULT，否则既有行无法升级",
                            tokens.get(column).cloned().unwrap_or_default()
                        ));
                    }
                }
            }
        }
        if let Some(table) = dropped_table(statement) {
            if !rebuild_marked {
                return Err(format!(
                    "{name}: DROP TABLE {table} 必须在文件头用 `-- rebuild-ok` 说明这是表重建"
                ));
            }
            if !has_rebuild(&statements, table) {
                return Err(format!(
                    "{name}: DROP TABLE {table} 缺少重建四步（CREATE TABLE {table}_new / \
                     INSERT INTO {table}_new ... FROM {table} / DROP TABLE {table} / \
                     ALTER TABLE {table}_new RENAME TO {table}）"
                ));
            }
        }
    }
    Ok(())
}

struct Migration {
    file_name: String,
    number: u32,
    body: String,
}

fn load_migrations(directory: &Path) -> Vec<Migration> {
    let name_pattern =
        Regex::new(r"^(\d{4})_([a-z][a-z0-9]*(?:_[a-z0-9]+)*)\.sql$").expect("static regex");
    let mut migrations = Vec::new();
    for entry in fs::read_dir(directory).expect("migrations dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|value| value.to_str()) != Some("sql") {
            continue;
        }
        let file_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .expect("utf-8 file name")
            .to_owned();
        let captures = name_pattern.captures(&file_name).unwrap_or_else(|| {
            panic!("迁移文件名必须形如 <4 位编号>_<小写下划线名>.sql，实际为 {file_name}")
        });
        migrations.push(Migration {
            number: captures[1].parse().expect("numeric prefix"),
            body: normalize(&fs::read_to_string(&path).expect("read migration")),
            file_name,
        });
    }
    migrations.sort_by_key(|left| left.number);
    migrations
}

fn published_rebuilds() -> BTreeMap<&'static str, &'static str> {
    PUBLISHED_REBUILDS.into_iter().collect()
}

fn check_migrations(
    migrations: &[Migration],
    published: &BTreeMap<&str, &str>,
) -> Result<(), String> {
    for (expected, migration) in (1_u32..).zip(migrations.iter()) {
        if migration.number != expected {
            return Err(format!(
                "迁移编号必须从 1 起连续：期望 {expected:04}，实际 {}（{}）",
                migration.number, migration.file_name
            ));
        }
    }
    for migration in migrations {
        match published.get(migration.file_name.as_str()) {
            Some(hash) => {
                let actual = sha256_hex(&migration.body);
                if &actual != hash {
                    return Err(format!(
                        "{}: 已发布的迁移被改动（校验和 {actual}），既有用户的库会升级失败",
                        migration.file_name
                    ));
                }
            }
            None => check_sql(&migration.file_name, &migration.body)?,
        }
    }
    Ok(())
}

fn run(sql: &str) -> Result<(), String> {
    let migration = Migration {
        file_name: "0001_example.sql".to_owned(),
        number: 1,
        body: normalize(sql),
    };
    check_migrations(&[migration], &BTreeMap::new())
}

#[test]
fn every_migration_passes_the_lint() {
    let migrations = load_migrations(&migrations_dir());
    assert!(
        migrations.len() >= 30,
        "expected the shipped migrations, found {}",
        migrations.len()
    );
    if let Err(error) = check_migrations(&migrations, &published_rebuilds()) {
        panic!("{error}");
    }
}

#[test]
fn valid_table_rebuild_passes() {
    run("-- rebuild-ok: llm_calls 需要修改 CHECK 约束。\n\
         PRAGMA defer_foreign_keys = ON;\n\
         CREATE TABLE llm_calls_new (call_id TEXT PRIMARY KEY, status TEXT NOT NULL);\n\
         INSERT INTO llm_calls_new(call_id, status) SELECT call_id, status FROM llm_calls;\n\
         DROP TABLE llm_calls;\n\
         ALTER TABLE llm_calls_new RENAME TO llm_calls;\n\
         CREATE INDEX llm_calls_created ON llm_calls(status);\n")
    .expect("a complete rebuild is allowed");
}

#[test]
fn drop_table_without_rebuild_ok_fails() {
    let error = run("CREATE TABLE a (x INTEGER);\nDROP TABLE a;\n").expect_err("must fail");
    assert!(error.contains("rebuild-ok"), "{error}");
}

#[test]
fn drop_unrelated_table_even_with_rebuild_ok_fails() {
    // 标记了重建，但只重建了 `a`：顺手删掉的 `b` 没有对应四步。
    let error = run("-- rebuild-ok\n\
                     CREATE TABLE a_new (x INTEGER);\n\
                     INSERT INTO a_new(x) SELECT x FROM a;\n\
                     DROP TABLE a;\n\
                     ALTER TABLE a_new RENAME TO a;\n\
                     DROP TABLE b;\n")
    .expect_err("must fail");
    assert!(error.contains("DROP TABLE b"), "{error}");
}

#[test]
fn add_not_null_column_without_default_fails() {
    let error =
        run("ALTER TABLE llm_calls ADD COLUMN purpose TEXT NOT NULL;\n").expect_err("must fail");
    assert!(error.contains("DEFAULT"), "{error}");
    run("ALTER TABLE llm_calls ADD COLUMN purpose TEXT NOT NULL DEFAULT 'chat' CHECK (purpose IN ('chat', 'title'));\n")
        .expect("a defaulted NOT NULL column is allowed");
    run("ALTER TABLE llm_calls ADD COLUMN note TEXT;\n").expect("a nullable column is allowed");
}

#[test]
fn comments_and_strings_do_not_count_as_statements() {
    run("-- DROP TABLE llm_calls;\n\
         /* DROP TABLE llm_calls; */\n\
         CREATE TABLE notes (body TEXT DEFAULT '; DROP TABLE x;');\n")
    .expect("keywords inside comments and strings must be ignored");
}
