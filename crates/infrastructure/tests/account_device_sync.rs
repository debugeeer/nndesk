//! SQLite v4 账号归属、服务端权威字段与本地扩展保留测试。
//!
//! @author kongweiguang

use std::error::Error;

use chrono::Utc;
use nndesk_application::ports::storage::DeviceRepository;
use nndesk_domain::{
    AccessMode, AccountHostSnapshot, AccountScope, Device, DeviceOs, DeviceStatus,
    EndpointIdentity, LocalDeviceProvenance, MacAddress, QuickLaunchApp, QuickLaunchPreset,
    StreamProfile, WakeOnLanConfig,
};
use nndesk_infrastructure::{CURRENT_DEVICE_DB_SCHEMA_VERSION, SqliteDeviceRepository};
use rusqlite::{Connection, params};
use tempfile::tempdir;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// 构造领域层认可的测试节点标识。
fn endpoint(raw: &str) -> EndpointIdentity {
    EndpointIdentity::parse(raw).expect("valid endpoint")
}

/// 构造带有完整服务器字段的账号主机快照。
fn host(
    id: &str,
    name: &str,
    favorite: bool,
    wol: Option<WakeOnLanConfig>,
    online: bool,
) -> AccountHostSnapshot {
    AccountHostSnapshot {
        endpoint_id: endpoint(id),
        name: name.to_owned(),
        os: DeviceOs::Windows,
        favorite,
        wol,
        relay_url: Some("https://relay.example.test".to_owned()),
        direct_addrs: vec!["192.0.2.10:4433".to_owned()],
        online,
        last_seen_at: Some(Utc::now()),
    }
}

/// 构造 v3 设备簿并写入旧设备及子表，用于验证 v4 迁移不改写用户资料。
fn create_v3_database(path: &std::path::Path, id: Uuid) -> TestResult {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE schema_migrations (
            version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL
         );
         CREATE TABLE devices (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
            os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
            favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)), group_name TEXT,
            lan_addresses_json TEXT NOT NULL, last_seen_at TEXT, created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL, wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
            default_profile_json TEXT NOT NULL, notes TEXT,
            last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick'
         );
         CREATE TABLE quick_launch_presets (
            id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
            name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
            preferred_display_id INTEGER, access_mode TEXT NOT NULL,
            FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
         );
         CREATE TABLE device_quick_apps (
            id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
            name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
            icon_key TEXT, sort_order INTEGER NOT NULL,
            launch_mode TEXT NOT NULL DEFAULT 'desktop_quick', app_id TEXT
         );",
    )?;
    let now = Utc::now().to_rfc3339();
    let profile = serde_json::to_string(&StreamProfile::office_true_color())?;
    conn.execute(
        "INSERT INTO devices (
            id, name, endpoint_id, os, status, discovery_source, favorite,
            lan_addresses_json, last_seen_at, created_at, updated_at,
            default_profile_json, notes, last_app_tab
         ) VALUES (?1, 'Migrated workstation', 'legacy-node-0001', 'windows', 'offline',
                  'saved', 1, '[]', NULL, ?2, ?2, ?3, 'keep these notes', 'standalone_app')",
        params![id.to_string(), now, profile],
    )?;
    conn.execute(
        "INSERT INTO quick_launch_presets (
            id, device_id, sort_order, name, description, profile_json,
            preferred_display_id, access_mode
         ) VALUES (?1, ?2, 0, 'Saved preset', 'keep preset', ?3, 2, 'full_control')",
        params![Uuid::new_v4().to_string(), id.to_string(), profile],
    )?;
    conn.execute(
        "INSERT INTO device_quick_apps (
            id, device_id, name, executable_path, args_json, icon_key,
            sort_order, launch_mode, app_id
         ) VALUES (?1, ?2, 'Saved app', 'C:/tools/saved.exe', ?3,
                  'saved-icon', 0, 'standalone_app', 'saved.app')",
        params![
            Uuid::new_v4().to_string(),
            id.to_string(),
            serde_json::to_string(&vec!["--safe".to_owned()])?,
        ],
    )?;
    conn.execute(
        "INSERT INTO schema_migrations(version, description, applied_at)
         VALUES (3, 'v3', ?1)",
        [now],
    )?;
    conn.pragma_update(None, "user_version", 3u32)?;
    Ok(())
}

/// 确认 v3 升级保留稳定设备主键、来源默认值、备注、预设、快速应用與页签。
#[tokio::test]
async fn v3_migration_preserves_device_and_local_extension_data() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("v3.sqlite");
    let id = Uuid::new_v4();
    create_v3_database(&path, id)?;

    let repo = SqliteDeviceRepository::open(&path)?;
    assert_eq!(
        repo.schema_version().await?,
        CURRENT_DEVICE_DB_SCHEMA_VERSION
    );
    let devices = repo.list_devices().await?;
    assert_eq!(devices.len(), 1);
    let device = &devices[0];
    assert_eq!(device.id.0, id);
    assert_eq!(device.name, "Migrated workstation");
    assert_eq!(device.notes.as_deref(), Some("keep these notes"));
    assert_eq!(device.last_app_tab.as_str(), "standalone_app");
    assert_eq!(device.default_profile, StreamProfile::office_true_color());
    assert_eq!(device.presets.len(), 1);
    assert_eq!(device.presets[0].name, "Saved preset");
    assert_eq!(device.quick_apps.len(), 1);
    assert_eq!(device.quick_apps[0].app_id.as_deref(), Some("saved.app"));

    let conn = Connection::open(&path)?;
    let provenance: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE id = ?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(provenance, "legacy_unknown");
    let migration_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM schema_migrations WHERE version = 4",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(migration_count, 1);
    Ok(())
}

/// 确认账号 A/B 隔离且 A→B→A 同一端点复用主键并保留本地资料。
#[tokio::test]
async fn account_reconciliation_isolated_and_preserves_local_device_data() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("accounts.sqlite"))?;
    let now = Utc::now();
    let account_a = AccountScope::new("HTTPS://SERVER.EXAMPLE/", "alice");
    let account_b = AccountScope::new("https://server.example", "bob");
    let endpoint_id = endpoint("shared-host-0001");
    let mut local = Device::new("My local label", endpoint_id.clone(), DeviceOs::Linux, now)?;
    local.notes = Some("local notes survive account changes".to_owned());
    local.quick_apps.push(QuickLaunchApp {
        id: Uuid::new_v4(),
        launch_mode: Default::default(),
        app_id: Some("studio.editor".to_owned()),
        name: "Editor".to_owned(),
        executable_path: "C:/Apps/editor.exe".to_owned(),
        args: vec!["--safe".to_owned()],
        icon_key: None,
    });
    local.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "Local preset".to_owned(),
        description: "kept during sync".to_owned(),
        profile: StreamProfile::office_true_color(),
        preferred_display_id: Some(1),
        access_mode: AccessMode::FullControl,
    });
    repo.save_device(&local).await?;
    repo.set_device_provenance(local.id, LocalDeviceProvenance::ExplicitLocal)
        .await?;

    let custom_wol = WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF")?,
        broadcast_addr: "192.0.2.255".to_owned(),
        port: 9876,
    };
    let first_a = host(
        endpoint_id.as_str(),
        "Account A host",
        true,
        Some(custom_wol.clone()),
        true,
    );
    let synced_a = repo
        .reconcile_account_hosts(&account_a, std::slice::from_ref(&first_a), now)
        .await?;
    assert_eq!(synced_a[0].id, local.id);
    assert_eq!(synced_a[0].name, "Account A host");
    assert!(synced_a[0].favorite);
    assert_eq!(synced_a[0].wol, Some(custom_wol.clone()));
    assert_eq!(synced_a[0].notes, local.notes);
    assert_eq!(synced_a[0].quick_apps, local.quick_apps);
    assert_eq!(synced_a[0].presets, local.presets);

    let account_only = host("account-only-0001", "Account B only", false, None, false);
    let second_b = host(endpoint_id.as_str(), "Account B name", false, None, false);
    let synced_b = repo
        .reconcile_account_hosts(&account_b, &[second_b.clone(), account_only.clone()], now)
        .await?;
    assert_eq!(synced_b.len(), 2);
    assert_eq!(synced_b[0].id, local.id);
    let listed_a = repo.list_account_devices(&account_a).await?;
    assert_eq!(listed_a.len(), 1);
    assert_eq!(listed_a[0].name, "Account A host");
    assert_eq!(listed_a[0].wol, Some(custom_wol));
    let listed_b = repo.list_account_devices(&account_b).await?;
    assert_eq!(listed_b.len(), 2);
    assert!(listed_b.iter().any(|item| item.name == "Account B name"));
    assert!(
        !repo
            .is_device_in_account_scope(&account_a, &account_only.endpoint_id)
            .await?
    );
    assert!(
        repo.is_device_in_account_scope(&account_b, &account_only.endpoint_id)
            .await?
    );

    let updated_a = host(
        endpoint_id.as_str(),
        "Account A refreshed",
        false,
        None,
        false,
    );
    let returned_a = repo
        .reconcile_account_hosts(&account_a, &[updated_a], now)
        .await?;
    assert_eq!(returned_a[0].id, local.id);
    assert!(!returned_a[0].favorite);
    assert_eq!(returned_a[0].wol, None);
    assert_eq!(returned_a[0].notes, local.notes);
    assert_eq!(returned_a[0].quick_apps, local.quick_apps);
    assert_eq!(returned_a[0].presets, local.presets);

    let legacy = Device::new(
        "Legacy local",
        endpoint("legacy-local-0001"),
        DeviceOs::MacOs,
        now,
    )?;
    repo.save_device(&legacy).await?;
    let local_devices = repo.list_local_devices().await?;
    assert!(local_devices.iter().any(|item| item.id == local.id));
    assert!(local_devices.iter().any(|item| item.id == legacy.id));
    assert!(
        !local_devices
            .iter()
            .any(|item| item.endpoint_id == account_only.endpoint_id)
    );

    let emptied = repo.reconcile_account_hosts(&account_a, &[], now).await?;
    assert!(emptied.is_empty());
    assert!(repo.list_account_devices(&account_a).await?.is_empty());
    assert_eq!(repo.list_account_devices(&account_b).await?.len(), 2);
    repo.clear_account_scope(&account_b).await?;
    assert!(repo.list_account_devices(&account_b).await?.is_empty());
    assert!(
        !repo
            .remove_single_account_host(&account_b, &account_only.endpoint_id)
            .await?
    );

    let retained = repo
        .get_device(local.id)
        .await?
        .expect("device row retained");
    assert_eq!(
        retained.notes.as_deref(),
        Some("local notes survive account changes")
    );
    assert_eq!(retained.quick_apps, local.quick_apps);
    assert_eq!(retained.presets, local.presets);
    let conn = Connection::open(repo.db_path())?;
    let provenance: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE id = ?1",
        [local.id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(provenance, "explicit_local");
    let account_only_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM devices WHERE endpoint_id = ?1",
        [account_only.endpoint_id.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(account_only_count, 1);
    Ok(())
}

/// 确认单条增量 upsert 与解绑只改账号关系，不删除设备或本地资料。
#[tokio::test]
async fn single_host_upsert_and_remove_preserve_device_row() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("single.sqlite"))?;
    let scope = AccountScope::new("https://single.example/", "user");
    let snapshot = host("single-host-0001", "Single host", true, None, true);
    let created = repo
        .upsert_single_account_host(&scope, &snapshot, Utc::now())
        .await?;
    assert!(
        repo.is_device_in_account_scope(&scope, &snapshot.endpoint_id)
            .await?
    );
    assert!(
        repo.remove_single_account_host(&scope, &snapshot.endpoint_id)
            .await?
    );
    assert!(
        !repo
            .is_device_in_account_scope(&scope, &snapshot.endpoint_id)
            .await?
    );
    assert!(repo.get_device(created.id).await?.is_some());
    assert!(repo.list_local_devices().await?.is_empty());
    Ok(())
}

/// P0-06 回归测试：账号同步只写 `account_devices`，绝不覆盖 `explicit_local` 设备行或跨账号串改。
#[tokio::test]
async fn account_sync_never_overwrites_local_device_and_scopes_single_lookup() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("p0_06.sqlite"))?;
    let now = Utc::now();
    let account_a = AccountScope::new("https://a.example/", "alice");
    let account_b = AccountScope::new("https://a.example/", "bob");
    let endpoint_id = endpoint("local-workstation-0001");

    let mac_a = MacAddress::parse("AA:BB:CC:DD:EE:01")?;
    let mac_b = MacAddress::parse("AA:BB:CC:DD:EE:02")?;
    let mac_c = MacAddress::parse("AA:BB:CC:DD:EE:03")?;
    let local_wol = WakeOnLanConfig {
        mac_address: mac_a,
        broadcast_addr: "192.168.1.255".into(),
        port: 9,
    };
    let mut local = Device::new("家里电脑", endpoint_id.clone(), DeviceOs::Windows, now)?;
    local.favorite = false;
    local.wol = Some(local_wol.clone());
    local.notes = Some("本地备注".into());
    local.quick_apps.push(QuickLaunchApp {
        id: Uuid::new_v4(),
        launch_mode: Default::default(),
        app_id: Some("local.app".into()),
        name: "本地应用".into(),
        executable_path: "C:/Apps/local.exe".into(),
        args: vec!["--local".into()],
        icon_key: None,
    });
    local.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "本地预设".into(),
        description: "账号同步不可覆盖".into(),
        profile: StreamProfile::office_true_color(),
        preferred_display_id: Some(0),
        access_mode: AccessMode::FullControl,
    });
    repo.save_device(&local).await?;
    repo.set_device_provenance(local.id, LocalDeviceProvenance::ExplicitLocal)
        .await?;

    let host_a = host(
        endpoint_id.as_str(),
        "A 的工作站",
        true,
        Some(WakeOnLanConfig {
            mac_address: mac_b,
            broadcast_addr: "192.168.2.255".into(),
            port: 9,
        }),
        true,
    );
    repo.reconcile_account_hosts(&account_a, std::slice::from_ref(&host_a), now)
        .await?;

    let listed_a = repo.list_account_devices(&account_a).await?;
    assert_eq!(listed_a.len(), 1);
    let fetched_a = repo
        .get_account_device(&account_a, local.id)
        .await?
        .expect("account A device by id");
    for device in [&listed_a[0], &fetched_a] {
        assert_eq!(device.id, local.id);
        assert_eq!(device.name, "A 的工作站");
        assert!(device.favorite);
        assert_eq!(device.status, DeviceStatus::Online);
        assert_eq!(
            device.wol.as_ref().map(|wol| &wol.mac_address),
            Some(&mac_b)
        );
        assert_eq!(device.notes, local.notes);
        assert_eq!(device.presets, local.presets);
        assert_eq!(device.quick_apps, local.quick_apps);
    }

    let host_b = host(
        endpoint_id.as_str(),
        "B 的主机",
        false,
        Some(WakeOnLanConfig {
            mac_address: mac_c,
            broadcast_addr: "192.168.3.255".into(),
            port: 7,
        }),
        false,
    );
    repo.reconcile_account_hosts(&account_b, std::slice::from_ref(&host_b), now)
        .await?;

    // 账号 B 同步不影响账号 A 关联字段。
    let still_a = repo
        .get_account_device(&account_a, local.id)
        .await?
        .expect("account A still bound");
    assert_eq!(still_a.name, "A 的工作站");
    assert!(still_a.favorite);
    assert_eq!(still_a.status, DeviceStatus::Online);
    assert_eq!(
        still_a.wol.as_ref().map(|wol| &wol.mac_address),
        Some(&mac_b)
    );
    let fetched_b = repo
        .get_account_device(&account_b, local.id)
        .await?
        .expect("account B device by id");
    assert_eq!(fetched_b.name, "B 的主机");
    assert!(!fetched_b.favorite);
    assert_eq!(fetched_b.status, DeviceStatus::Offline);
    assert_eq!(
        fetched_b.wol.as_ref().map(|wol| &wol.mac_address),
        Some(&mac_c)
    );

    // 账号登出后本地设备行必须原封不动。
    repo.clear_account_scope(&account_a).await?;
    assert!(repo.list_account_devices(&account_a).await?.is_empty());
    assert!(
        repo.get_account_device(&account_a, local.id)
            .await?
            .is_none()
    );

    let locals = repo.list_local_devices().await?;
    assert_eq!(locals.len(), 1);
    let local_after = &locals[0];
    assert_eq!(local_after.id, local.id);
    assert_eq!(local_after.name, "家里电脑");
    assert!(!local_after.favorite);
    assert_eq!(local_after.wol, Some(local_wol));
    assert_eq!(local_after.notes, local.notes);
    assert_eq!(local_after.presets, local.presets);
    assert_eq!(local_after.quick_apps, local.quick_apps);
    Ok(())
}
