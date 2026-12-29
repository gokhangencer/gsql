//! Metadata queries for SQL Server. They return the columns that `catalog` reads.

use super::engine::Engine;

/// A schema change in progress must not block the explorer for long.
const PREFIX: &str = "SET LOCK_TIMEOUT 5000; ";

fn quote(name: &str) -> String {
    Engine::SqlServer.quote(name)
}

pub fn databases() -> String {
    format!(
        "{PREFIX}SELECT name FROM sys.databases WHERE state = 0 AND HAS_DBACCESS(name) = 1
         ORDER BY CASE WHEN database_id <= 4 THEN 1 ELSE 0 END, name"
    )
}

pub fn objects(database: &str) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT s.name, o.name, RTRIM(o.type), o.object_id, o.is_ms_shipped
         FROM {db}.sys.all_objects AS o JOIN {db}.sys.schemas AS s ON s.schema_id = o.schema_id
         WHERE o.type IN ('U', 'V', 'IF', 'TF', 'FT', 'SN')
            OR (o.is_ms_shipped = 0 AND o.type IN ('P', 'PC', 'FN', 'FS'))
         ORDER BY s.name, o.name"
    )
}

pub fn columns(database: &str, object: i64) -> String {
    let db = quote(database);
    format!(
        "{PREFIX}SELECT c.name,
            t.name + CASE
                WHEN t.name IN ('varchar', 'char', 'varbinary', 'binary')
                    THEN '(' + CASE c.max_length WHEN -1 THEN 'max' ELSE CAST(c.max_length AS varchar(10)) END + ')'
                WHEN t.name IN ('nvarchar', 'nchar')
                    THEN '(' + CASE c.max_length WHEN -1 THEN 'max' ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')'
                WHEN t.name IN ('decimal', 'numeric')
                    THEN '(' + CAST(c.precision AS varchar(3)) + ',' + CAST(c.scale AS varchar(3)) + ')'
                WHEN t.name IN ('datetime2', 'datetimeoffset', 'time')
                    THEN '(' + CAST(c.scale AS varchar(3)) + ')'
                ELSE '' END,
            c.is_nullable,
            CASE WHEN EXISTS (
                SELECT 1 FROM {db}.sys.indexes AS i
                JOIN {db}.sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                WHERE i.object_id = c.object_id AND i.is_primary_key = 1 AND ic.column_id = c.column_id
            ) THEN 1 ELSE 0 END,
            c.is_identity
         FROM {db}.sys.all_columns AS c JOIN {db}.sys.types AS t ON t.user_type_id = c.user_type_id
         WHERE c.object_id = {object} ORDER BY c.column_id"
    )
}

pub fn definition(database: &str, object: i64) -> String {
    format!("{PREFIX}SELECT definition FROM {}.sys.sql_modules WHERE object_id = {object}", quote(database))
}
