// SPDX-License-Identifier: GPL-3.0-or-later
//! 配置格式的版本迁移。
//!
//! 配置文件是**用户资产**：用户可能手工编辑过、在上面写过注释、也可能把它贴在论坛里。
//! 所以我们不能"读不动就报错"，而必须能在旧格式上继续工作。
//!
//! 机制很简单：文件里有一个 `format_version`；从该版本开始，按顺序应用
//! [`Migration`]，每一步把版本 +1，直到当前版本。迁移函数作用在**原始 TOML 表**上，
//! 因此可以改名、加默认值、拆分字段，而不受内部结构体变化的限制。
//!
//! 迁移过程中遇到不认识的结构不应当 panic：迁移函数返回 `Err(String)`，
//! 上层会把它变成一条明确的错误信息（包含"哪个版本升到哪个版本失败了"），
//! 用户至少知道该改哪里。

use crate::model::FORMAT_VERSION;

/// 一步迁移：把一个 TOML 表从版本 N 就地改造成版本 N+1。
///
/// 出错时返回人类可读的原因（会被包进 [`MigrateError::Step`]）。
pub type Migration = fn(&mut toml::Table) -> Result<(), String>;

/// 真实迁移表。索引 `i` 表示"从版本 `i` 升到 `i + 1`"。
///
/// 目前只有版本 1 一个版本，因此为空。新增迁移时：
///
/// ```ignore
/// pub const MIGRATIONS: &[Migration] = &[v1_to_v2];
///
/// /// v1 把 `hysteresis_up` / `hysteresis_down` 合并进了 `hysteresis` 内联表。
/// fn v1_to_v2(table: &mut toml::Table) -> Result<(), String> {
///     for curve in table.get_mut("curves").and_then(|v| v.as_array_of_tables_mut()).into_iter().flatten() {
///         // ... 就地改写 ...
///     }
///     Ok(())
/// }
/// ```
pub const MIGRATIONS: &[Migration] = &[];

/// 本程序支持的**最低**版本。低于它的文件会被拒绝，并提示用户重新生成配置。
pub const MIN_SUPPORTED_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MigrateError {
    #[error("format_version 必须是 0..={} 的整数", u32::MAX)]
    BadVersion,
    #[error("配置格式版本 {found} 高于本程序支持的 {supported}，请升级 limefan")]
    TooNew { found: u32, supported: u32 },
    #[error("配置格式版本 {found} 早于最低支持版本 {minimum}，请重新生成配置")]
    TooOld { found: u32, minimum: u32 },
    #[error("缺少从版本 {from} 升级到 {to} 的迁移函数")]
    NoMigration { from: u32, to: u32 },
    #[error("从版本 {from} 升级到 {to} 失败：{reason}")]
    Step { from: u32, to: u32, reason: String },
}

/// 读出 `format_version`。`None` 表示文件里没有这个字段。
///
/// **缺失时按"当前版本"处理**（见 [`migrate_with`]）：我们自己写出的文件永远带版本号，
/// 所以缺版本号的只可能是用户手写的片段——把它当成古代格式拒绝加载，对用户毫无帮助。
pub fn read_version(table: &toml::Table) -> Result<Option<u32>, MigrateError> {
    match table.get("format_version") {
        None => Ok(None),
        Some(value) => {
            let version = value.as_integer().ok_or(MigrateError::BadVersion)?;
            u32::try_from(version).map(Some).map_err(|_| MigrateError::BadVersion)
        }
    }
}

/// 用真实迁移表把 `table` 就地升级到 [`FORMAT_VERSION`]。
pub fn migrate(table: &mut toml::Table) -> Result<u32, MigrateError> {
    migrate_with(MIGRATIONS, table, FORMAT_VERSION, MIN_SUPPORTED_VERSION)
}

/// 可注入迁移表的版本，便于对迁移机制本身做单元测试。
pub fn migrate_with(
    migrations: &[Migration],
    table: &mut toml::Table,
    target: u32,
    minimum: u32,
) -> Result<u32, MigrateError> {
    let mut version = read_version(table)?.unwrap_or(target);
    if version > target {
        return Err(MigrateError::TooNew { found: version, supported: target });
    }
    while version < target {
        let Some(migration) = migrations.get(version as usize) else {
            return Err(MigrateError::NoMigration { from: version, to: target });
        };
        let from = version;
        migration(table).map_err(|reason| MigrateError::Step { from, to: from + 1, reason })?;
        version = from + 1;
        table.insert("format_version".to_string(), toml::Value::Integer(i64::from(version)));
    }
    if version < minimum {
        return Err(MigrateError::TooOld { found: version, minimum });
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> toml::Table {
        text.parse::<toml::Table>().expect("valid toml")
    }

    #[test]
    fn missing_version_is_reported_as_none() {
        let table = parse("curves = []");
        assert_eq!(read_version(&table).unwrap(), None);
    }

    #[test]
    fn missing_version_is_treated_as_current() {
        let mut table = parse("curves = []");
        assert_eq!(migrate(&mut table).unwrap(), FORMAT_VERSION);
    }

    #[test]
    fn non_integer_version_is_rejected() {
        let table = parse(r#"format_version = "one""#);
        assert_eq!(read_version(&table), Err(MigrateError::BadVersion));
    }

    #[test]
    fn negative_version_is_rejected() {
        let table = parse("format_version = -1");
        assert_eq!(read_version(&table), Err(MigrateError::BadVersion));
    }

    #[test]
    fn too_new_version_is_rejected() {
        let mut table = parse("format_version = 99");
        assert_eq!(migrate(&mut table), Err(MigrateError::TooNew { found: 99, supported: FORMAT_VERSION }));
    }

    #[test]
    fn current_version_is_a_noop() {
        let mut table = parse(&format!("format_version = {FORMAT_VERSION}"));
        assert_eq!(migrate(&mut table).unwrap(), FORMAT_VERSION);
    }

    #[test]
    fn missing_migration_is_reported() {
        let mut table = parse("format_version = 0");
        assert_eq!(migrate_with(&[], &mut table, 1, 1), Err(MigrateError::NoMigration { from: 0, to: 1 }));
    }

    #[test]
    fn migration_chain_runs_in_order_and_bumps_version() {
        fn v0_to_v1(table: &mut toml::Table) -> Result<(), String> {
            table.insert("a".into(), toml::Value::Integer(1));
            Ok(())
        }
        fn v1_to_v2(table: &mut toml::Table) -> Result<(), String> {
            let a = table.get("a").and_then(toml::Value::as_integer).unwrap_or_default();
            table.insert("b".into(), toml::Value::Integer(a + 1));
            Ok(())
        }
        let mut table = parse("format_version = 0\nsomething = true");
        let version = migrate_with(&[v0_to_v1, v1_to_v2], &mut table, 2, 1).unwrap();
        assert_eq!(version, 2);
        assert_eq!(table["format_version"].as_integer(), Some(2));
        assert_eq!(table["a"].as_integer(), Some(1));
        assert_eq!(table["b"].as_integer(), Some(2));
        assert_eq!(table["something"].as_bool(), Some(true), "未知字段必须保留");
    }

    #[test]
    fn failing_migration_reports_the_step() {
        fn boom(_: &mut toml::Table) -> Result<(), String> {
            Err("字段 housings 不存在".into())
        }
        let mut table = parse("format_version = 0");
        let error = migrate_with(&[boom], &mut table, 1, 1).unwrap_err();
        assert_eq!(error, MigrateError::Step { from: 0, to: 1, reason: "字段 housings 不存在".into() });
    }

    #[test]
    fn too_old_version_is_rejected() {
        let mut table = parse("format_version = 1");
        assert_eq!(migrate_with(&[], &mut table, 1, 5), Err(MigrateError::TooOld { found: 1, minimum: 5 }));
    }
}
