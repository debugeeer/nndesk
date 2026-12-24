//! 真实文件 SQLite 并发迁移回归：v2/v3 升级到 v4 必须幂等且数据无损。
//!
//! @author kongweiguang

use std::sync::{Arc, Barrier};

use rusqlite::{Connection, params};
use tempfile::tempdir;

/// 构造含真实设备与快速应用数据的旧版数据库，避免并发测试只验证空库 DDL。
fn create_legacy_database(path: &std::path::Path, version: u32) {
    assert!(version == 2 || version == 3);
    let conn = Connection::open(path).expect("open legacy database");
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE schema_migrations (
             version INTEGER PRIMARY KEY,
             description TEXT NOT NULL,
             applied_at TEXT NOT NULL
         );
         CREATE TABLE devices (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             endpoint_id TEXT NOT NULL UNIQUE,
             os TEXT NOT NULL,
             status TEXT NOT NULL,
             discovery_source TEXT NOT NULL,
             favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
             group_name TEXT,
             lan_addresses_json TEXT NOT NULL,
             last_seen_at TEXT,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             wol_mac TEXT,
             wol_broadcast_addr TEXT,
             wol_port INTEGER,
             default_profile_json TEXT NOT NULL,
             notes TEXT
         );
         CREATE TABLE quick_launch_presets (
             id TEXT PRIMARY KEY,
             device_id TEXT NOT NULL,
             sort_order INTEGER NOT NULL,
             name TEXT NOT NULL,
             description TEXT NOT NULL,
             profile_json TEXT NOT NULL,
             preferred_display_id INTEGER,
             access_mode TEXT NOT NULL,
             FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
         );
         CREATE TABLE device_quick_apps (
             id TEXT PRIMARY KEY,
             device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
             name TEXT NOT NULL,
             executable_path TEXT NOT NULL,
             args_json TEXT NOT NULL,
             icon_key TEXT,
             sort_order INTEGER NOT NULL
         );
         CREATE INDEX idx_devices_endpoint_id ON devices(endpoint_id);
         CREATE INDEX idx_quick_apps_device_order
             ON device_quick_apps(device_id, sort_order ASC);",
    )
    .expect("create legacy schema");
    let profile =
        serde_json::to_string(&nndesk_domain::StreamProfile::balanced()).expect("profile json");
    conn.execute(
        "INSERT INTO devices (
             id, name, endpoint_id, os, status, discovery_source, favorite,
             lan_addresses_json, last_seen_at, created_at, updated_at,
             default_profile_json, notes
         ) VALUES (
             '11111111-1111-1111-1111-111111111111', 'Legacy-Workstation',
             'node-legacy-11223344', 'windows', 'offline', 'saved', 1,
             '[]', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
             ?1, 'keep-legacy-notes'
         )",
        [&profile],
    )
    .expect("insert legacy device");
    conn.execute(
        "INSERT INTO device_quick_apps (
             id, device_id, name, executable_path, args_json, icon_key, sort_order
         ) VALUES (
             '22222222-2222-2222-2222-222222222222',
             '11111111-1111-1111-1111-111111111111',
             'Legacy-App', 'C:/Tools/legacy.exe', '[]', 'legacy-icon', 0
         )",
        [],
    )
    .expect("insert legacy app");
    for migration in 1..=2 {
        conn.execute(
            "INSERT INTO schema_migrations(version, description, applied_at)
             VALUES (?1, 'legacy', '2026-01-01T00:00:00Z')",
            [migration],
        )
        .expect("insert migration history");
    }
    if version == 3 {
        conn.execute_batch(
            "ALTER TABLE device_quick_apps ADD COLUMN launch_mode TEXT NOT NULL DEFAULT 'desktop_quick';
             ALTER TABLE device_quick_apps ADD COLUMN app_id TEXT;
             ALTER TABLE devices ADD COLUMN last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick';
             DROP INDEX idx_quick_apps_device_order;
             CREATE INDEX idx_quick_apps_device_order
                 ON device_quick_apps(device_id, launch_mode, sort_order ASC);
             UPDATE device_quick_apps
             SET launch_mode = 'standalone_app', app_id = 'saved.app';
             UPDATE devices SET last_app_tab = 'standalone_app';
             INSERT INTO schema_migrations(version, description, applied_at)
             VALUES (3, 'v3', '2026-01-01T00:00:00Z');",
        )
        .expect("upgrade fixture to v3");
    }
    // v1 迁移已启用 WAL；旧库夹具也保持该真实状态，避免把 WAL 首次切换的锁竞争混入本回归。
    conn.execute_batch("PRAGMA journal_mode=WAL;")
        .expect("enable legacy WAL");
    conn.pragma_update(None, "user_version", version)
        .expect("set legacy version");
}

/// 用屏障同时启动两个真实仓储连接，并检查最终版本、迁移历史及旧数据。
fn run_concurrent_upgrade(version: u32, rounds: usize) {
    for round in 0..rounds {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join(format!("legacy-v{version}.sqlite"));
        create_legacy_database(&path, version);
        let barrier = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                nndesk_infrastructure::SqliteDeviceRepository::open(&path)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            }));
        }
        barrier.wait();
        for worker in workers {
            let result = worker.join().expect("migration worker panic");
            assert!(
                result.is_ok(),
                "v{version} 第 {round} 轮并发升级失败：{:?}",
                result.err()
            );
        }

        let conn = Connection::open(&path).expect("open upgraded database");
        let actual_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read version");
        assert_eq!(actual_version, 4);
        let name: String = conn
            .query_row("SELECT name FROM devices", [], |row| row.get(0))
            .expect("read device");
        let notes: String = conn
            .query_row("SELECT notes FROM devices", [], |row| row.get(0))
            .expect("read notes");
        let app_name: String = conn
            .query_row("SELECT name FROM device_quick_apps", [], |row| row.get(0))
            .expect("read app");
        let launch_mode: String = conn
            .query_row("SELECT launch_mode FROM device_quick_apps", [], |row| {
                row.get(0)
            })
            .expect("read launch mode");
        let app_id: Option<String> = conn
            .query_row("SELECT app_id FROM device_quick_apps", [], |row| row.get(0))
            .expect("read app id");
        assert_eq!(name, "Legacy-Workstation");
        assert_eq!(notes, "keep-legacy-notes");
        assert_eq!(app_name, "Legacy-App");
        if version == 2 {
            assert_eq!(launch_mode, "desktop_quick");
            assert_eq!(app_id, None);
        } else {
            assert_eq!(launch_mode, "standalone_app");
            assert_eq!(app_id.as_deref(), Some("saved.app"));
        }
        for migration in [3, 4] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                    params![migration],
                    |row| row.get(0),
                )
                .expect("count migration");
            assert_eq!(count, 1, "v{version} 迁移 {migration} 必须只记录一次");
        }
    }
}

#[test]
fn concurrent_v2_to_v4_upgrades_are_idempotent_and_preserve_data() {
    run_concurrent_upgrade(2, 12);
}

#[test]
fn concurrent_v3_to_v4_upgrades_are_idempotent_and_preserve_data() {
    run_concurrent_upgrade(3, 4);
}
