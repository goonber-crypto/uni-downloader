//! Task 6.4: a settings file moves the user's choices to another PC and carries no
//! secret and nothing that belongs to this PC.

use udl_core::{Queue, db::Db};

#[tokio::test]
async fn settings_file_round_trip_without_secrets() {
    let a = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    a.set_setting("dest", r"D:\Downloads").unwrap();
    a.set_max_active(5).await.unwrap();
    a.set_upload_cap("2000000").unwrap();
    a.set_download_limit(3_000_000).unwrap();
    a.set_warp_only(true).unwrap();
    a.set_want_tunnel(true).unwrap();
    a.set_setting("seed_rules", r#"{"ratio":2.0,"minutes":30}"#)
        .unwrap();
    // A tunnel names its keychain entry; the private key itself is never in the database.
    a.set_setting("tunnel", r#"{"name":"x","key_ref":"file-1"}"#)
        .unwrap();
    a.set_setting("upload_measured", "1000,1").unwrap();

    let file = a.export_settings().unwrap();
    for bad in [
        "PrivateKey",
        "private",
        "key_ref",
        "\"tunnel\":",
        "measured",
    ] {
        assert!(!file.contains(bad), "{bad} in {file}");
    }

    let b = Queue::with_db(Db::memory().unwrap()).await.unwrap();
    b.import_settings(&file).await.unwrap();
    assert_eq!(b.export_settings().unwrap(), file);
    assert_eq!(b.max_active(), 5);
    assert_eq!(b.upload_cap().unwrap(), "2000000");
    assert_eq!(b.download_limit(), 3_000_000);
    assert!(b.net_status().want_tunnel);

    assert!(b.import_settings("not json").await.is_err());
    assert!(
        b.import_settings(r#"{"upload_cap":"fast"}"#).await.is_err(),
        "values are checked"
    );
}
