//! End-to-end check: two independent cores discover each other and exchange
//! a multi-megabyte file in both directions. Downloads land in the local VFS
//! (the folder the local panel is showing), never in an external directory.

use std::path::Path;
use std::time::Duration;

use filink_core::{Core, CoreEvent};
use filink_vfs::SystemVfs;
use uuid::Uuid;

/// Virtual path of a physical directory in the host's local panel.
fn local_v(path: &Path) -> String {
    SystemVfs::virtual_path(path).unwrap()
}

fn local_join(path: &Path, tail: &str) -> String {
    format!("{}/{}", local_v(path), tail.trim_start_matches('/'))
}

async fn wait_for_alias(core: &Core, alias: &str) -> String {
    for _ in 0..150 {
        if let Some(device) = core
            .devices()
            .await
            .into_iter()
            .find(|device| device.info.alias == alias)
        {
            return device.info.fingerprint;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("peer {alias} was not discovered");
}

#[tokio::test(flavor = "multi_thread")]
async fn transfers_between_two_cores() {
    let base = std::env::temp_dir().join(format!("filink-e2e-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), true).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-A".into()).await.unwrap();
    b.set_alias("E2E-B".into()).await.unwrap();

    let payload = vec![0x5Au8; 5 * 1024 * 1024];
    std::fs::write(b_share.join("big.bin"), &payload).unwrap();
    std::fs::write(a_share.join("up.bin"), &payload).unwrap();

    a.start().await.unwrap();
    b.start().await.unwrap();

    let b_fp = wait_for_alias(&a, "E2E-B").await;
    let mut events = a.subscribe();
    let a_share_v = local_v(&a_share);

    // Download B -> A, into A's local panel folder (the whole PC tree).
    let dest = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/big.bin", &a_share_v),
    )
    .await
    .expect("download hung")
    .expect("download failed");
    assert_eq!(dest, local_join(&a_share, "big.bin"));
    assert_eq!(std::fs::read(a_share.join("big.bin")).unwrap(), payload);

    // Copying the same file again must not overwrite the first copy.
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/big.bin", &a_share_v),
    )
    .await
    .expect("second download hung")
    .expect("second download failed");
    assert_eq!(second, local_join(&a_share, "big (1).bin"));
    assert!(a_share.join("big (1).bin").exists());

    // And into a nested folder of the local VFS.
    std::fs::create_dir(a_share.join("incoming")).unwrap();
    let incoming_v = local_join(&a_share, "incoming");
    let nested = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/big.bin", &incoming_v),
    )
    .await
    .expect("nested download hung")
    .expect("nested download failed");
    assert_eq!(nested, local_join(&a_share, "incoming/big.bin"));
    assert_eq!(
        std::fs::read(a_share.join("incoming").join("big.bin")).unwrap(),
        payload
    );

    let mut done_download = false;
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
        if matches!(event, CoreEvent::TransferDone { .. }) {
            done_download = true;
        }
    }
    assert!(done_download, "no download completion event");

    // Upload A -> B.
    let up_local = local_join(&a_share, "up.bin");
    tokio::time::timeout(
        Duration::from_secs(30),
        a.upload(&b_fp, &up_local, "/"),
    )
    .await
    .expect("upload hung")
    .expect("upload failed");
    assert_eq!(std::fs::read(b_share.join("up.bin")).unwrap(), payload);

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// Directories are copied recursively in both directions. An existing folder
/// of the same name is never overwritten: the copy lands next to it with a
/// ` (1)` suffix, exactly like files do.
#[tokio::test(flavor = "multi_thread")]
async fn folders_copy_recursively_both_ways() {
    let base = std::env::temp_dir().join(format!("filink-e2e-dir-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), true).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-DIR-A".into()).await.unwrap();
    b.set_alias("E2E-DIR-B".into()).await.unwrap();

    // B exposes a nested folder tree.
    let docs = b_share.join("docs");
    std::fs::create_dir_all(docs.join("nested").join("deep")).unwrap();
    std::fs::write(docs.join("readme.txt"), b"read me").unwrap();
    std::fs::write(docs.join("nested").join("a.bin"), vec![1u8; 300_000]).unwrap();
    std::fs::write(docs.join("nested").join("deep").join("b.txt"), b"deep").unwrap();
    // A exposes a folder to upload.
    let photos = a_share.join("photos");
    std::fs::create_dir_all(photos.join("2026")).unwrap();
    std::fs::write(photos.join("cover.jpg"), vec![2u8; 128 * 1024]).unwrap();
    std::fs::write(photos.join("2026").join("party.jpg"), b"jpg").unwrap();

    a.start().await.unwrap();
    b.start().await.unwrap();
    let b_fp = wait_for_alias(&a, "E2E-DIR-B").await;
    let a_share_v = local_v(&a_share);

    // Download the whole folder B -> A.
    let dest = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/docs", &a_share_v),
    )
    .await
    .expect("folder download hung")
    .expect("folder download failed");
    assert_eq!(dest, local_join(&a_share, "docs"));
    assert_eq!(std::fs::read(a_share.join("docs").join("readme.txt")).unwrap(), b"read me");
    assert_eq!(
        std::fs::read(a_share.join("docs").join("nested").join("a.bin")).unwrap().len(),
        300_000
    );
    assert_eq!(
        std::fs::read(a_share.join("docs").join("nested").join("deep").join("b.txt")).unwrap(),
        b"deep"
    );

    // Copying the same folder again must not overwrite the first copy.
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/docs", &a_share_v),
    )
    .await
    .expect("second folder download hung")
    .expect("second folder download failed");
    assert_eq!(second, local_join(&a_share, "docs (1)"));
    assert!(a_share.join("docs (1)").join("readme.txt").exists());

    // Upload the whole folder A -> B.
    let photos_v = local_join(&a_share, "photos");
    let uploaded = tokio::time::timeout(
        Duration::from_secs(30),
        a.upload(&b_fp, &photos_v, "/"),
    )
    .await
    .expect("folder upload hung")
    .expect("folder upload failed");
    assert_eq!(uploaded, "/photos");
    assert_eq!(std::fs::read(b_share.join("photos").join("cover.jpg")).unwrap().len(), 128 * 1024);
    assert_eq!(
        std::fs::read(b_share.join("photos").join("2026").join("party.jpg")).unwrap(),
        b"jpg"
    );
    // Uploading again gets a fresh folder instead of merging into the first.
    let uploaded_again = tokio::time::timeout(
        Duration::from_secs(30),
        a.upload(&b_fp, &photos_v, "/"),
    )
    .await
    .expect("second folder upload hung")
    .expect("second folder upload failed");
    assert_eq!(uploaded_again, "/photos (1)");

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// Folder and file mutations on both sides: create a directory, rename, delete.
#[tokio::test(flavor = "multi_thread")]
async fn local_and_peer_mutations() {
    let base = std::env::temp_dir().join(format!("filink-e2e-mut-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), true).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-MUT-A".into()).await.unwrap();
    b.set_alias("E2E-MUT-B".into()).await.unwrap();
    a.start().await.unwrap();
    b.start().await.unwrap();
    let b_fp = wait_for_alias(&a, "E2E-MUT-B").await;

    // Local: mkdir, rename, delete (inside the host's full PC tree).
    let newdir_v = local_join(&a_share, "newdir");
    let renamed_v = local_join(&a_share, "renamed");
    a.make_dir_local(&newdir_v).await.unwrap();
    assert!(a_share.join("newdir").is_dir());
    a.rename_local(&newdir_v, &renamed_v).await.unwrap();
    assert!(a_share.join("renamed").is_dir());
    std::fs::write(a_share.join("renamed").join("f.txt"), b"x").unwrap();
    // A non-empty directory is not removed by a plain delete.
    assert!(a.delete_local(&renamed_v).await.is_err());
    a.delete_local(&local_join(&a_share, "renamed/f.txt")).await.unwrap();
    a.delete_local(&renamed_v).await.unwrap();
    assert!(!a_share.join("renamed").exists());
    // Traversal is refused on the local side too.
    assert!(a.make_dir_local("/../escape").await.is_err());
    // The synthetic root itself is not a writable directory.
    assert!(a.make_dir_local("/").await.is_err());

    // Peer: mkdir, rename, delete on B, driven by A.
    a.make_dir_peer(&b_fp, "/from-a").await.unwrap();
    assert!(b_share.join("from-a").is_dir());
    std::fs::write(b_share.join("from-a").join("f.txt"), b"y").unwrap();
    a.rename_peer(&b_fp, "/from-a/f.txt", "/from-a/g.txt").await.unwrap();
    assert!(b_share.join("from-a").join("g.txt").is_file());
    a.delete_peer(&b_fp, "/from-a/g.txt").await.unwrap();
    a.delete_peer(&b_fp, "/from-a").await.unwrap();
    assert!(!b_share.join("from-a").exists());

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// A pre-cancelled transfer stops before touching the network: no partial file
/// is left behind on either side and the UI gets `TransferCancelled` with the
/// caller's transfer id.
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_transfer_reports_and_cleans_up() {
    let base = std::env::temp_dir().join(format!("filink-e2e-cancel-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), true).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-CANCEL-A".into()).await.unwrap();
    b.set_alias("E2E-CANCEL-B".into()).await.unwrap();
    std::fs::write(b_share.join("big.bin"), vec![5u8; 256 * 1024]).unwrap();
    std::fs::write(a_share.join("up.bin"), vec![6u8; 256 * 1024]).unwrap();

    a.start().await.unwrap();
    b.start().await.unwrap();
    let b_fp = wait_for_alias(&a, "E2E-CANCEL-B").await;

    // Download with the flag already raised.
    let a_share_v = local_v(&a_share);
    let mut events = a.subscribe();
    let cancel = filink_core::Cancel::new();
    cancel.cancel();
    let err = a
        .download_with("dl-cancelled".into(), &b_fp, "/big.bin", &a_share_v, Some(cancel))
        .await
        .expect_err("a cancelled download must fail");
    assert!(err.is_cancelled(), "unexpected error: {err}");
    assert!(!a_share.join("big.bin").exists(), "no partial file may remain");

    let mut saw_event = false;
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        if let CoreEvent::TransferCancelled { id, .. } = event
            && id == "dl-cancelled"
        {
            saw_event = true;
        }
    }
    assert!(saw_event, "TransferCancelled with the caller's id expected");

    // Upload with the flag already raised.
    let cancel = filink_core::Cancel::new();
    cancel.cancel();
    let up_local = local_join(&a_share, "up.bin");
    let err = a
        .upload_with("up-cancelled".into(), &b_fp, &up_local, "/", Some(cancel))
        .await
        .expect_err("a cancelled upload must fail");
    assert!(err.is_cancelled(), "unexpected error: {err}");
    assert!(!b_share.join("up.bin").exists(), "nothing may reach the peer");

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// A folder copy reports one cumulative progress bar for all files: finishing
/// the first file of a multi-file folder must not look like 100 % of the copy.
#[tokio::test(flavor = "multi_thread")]
async fn folder_transfer_progress_covers_all_files() {
    let base = std::env::temp_dir().join(format!("filink-e2e-progress-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), true).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-PROG-A".into()).await.unwrap();
    b.set_alias("E2E-PROG-B".into()).await.unwrap();

    let file_size = 1_200_000usize;
    let module_b = b_share.join("module");
    std::fs::create_dir_all(&module_b).unwrap();
    std::fs::write(module_b.join("one.bin"), vec![1u8; file_size]).unwrap();
    std::fs::write(module_b.join("two.bin"), vec![2u8; file_size]).unwrap();

    let module_a = a_share.join("module");
    std::fs::create_dir_all(&module_a).unwrap();
    std::fs::write(module_a.join("one.bin"), vec![3u8; file_size]).unwrap();
    std::fs::write(module_a.join("two.bin"), vec![4u8; file_size]).unwrap();

    a.start().await.unwrap();
    b.start().await.unwrap();
    let b_fp = wait_for_alias(&a, "E2E-PROG-B").await;
    let total = (file_size * 2) as u64;

    // Download folder B -> A into a fresh subfolder.
    std::fs::create_dir(a_share.join("incoming")).unwrap();
    let incoming_v = local_join(&a_share, "incoming");
    let mut events = a.subscribe();
    let cancel = filink_core::Cancel::new();
    let dest = tokio::time::timeout(
        Duration::from_secs(30),
        a.download_with(
            "dl-folder".into(),
            &b_fp,
            "/module",
            &incoming_v,
            Some(cancel),
        ),
    )
    .await
    .expect("folder download hung")
    .expect("folder download failed");
    assert_eq!(dest, local_join(&a_share, "incoming/module"));
    let mut samples = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
        match &event {
            CoreEvent::TransferProgress { id, done, total: sample_total, .. }
                if id == "dl-folder" =>
            {
                samples.push((*done, *sample_total));
            }
            CoreEvent::TransferDone { id, .. } if id == "dl-folder" => break,
            _ => {}
        }
    }
    assert!(!samples.is_empty(), "folder download emitted no progress");
    assert!(
        samples.iter().all(|&(_, sample_total)| sample_total == total),
        "folder progress must use the whole folder size: {samples:?}"
    );
    assert!(
        samples
            .iter()
            .any(|&(done, _)| done > 0 && done < total),
        "first file must not jump straight to 100 %: {samples:?}"
    );

    // Upload folder A -> B.
    let mut events = a.subscribe();
    let module_a_v = local_join(&a_share, "module");
    let cancel = filink_core::Cancel::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        a.upload_with(
            "up-folder".into(),
            &b_fp,
            &module_a_v,
            "/",
            Some(cancel),
        ),
    )
    .await
    .expect("folder upload hung")
    .expect("folder upload failed");
    let mut samples = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
        match &event {
            CoreEvent::TransferProgress { id, done, total: sample_total, .. }
                if id == "up-folder" =>
            {
                samples.push((*done, *sample_total));
            }
            CoreEvent::TransferDone { id, .. } if id == "up-folder" => break,
            _ => {}
        }
    }
    assert!(!samples.is_empty(), "folder upload emitted no progress");
    assert!(
        samples.iter().all(|&(_, sample_total)| sample_total == total),
        "folder upload progress must use the whole folder size: {samples:?}"
    );
    assert!(
        samples
            .iter()
            .any(|&(done, _)| done > 0 && done < total),
        "first uploaded file must not jump straight to 100 %: {samples:?}"
    );
    assert_eq!(std::fs::read(b_share.join("module (1)").join("one.bin")).unwrap().len(), file_size);

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// `allowWrites = false` must block peers, not the local panel: the desktop
/// still saves a downloaded file into its own shared folder.
#[tokio::test(flavor = "multi_thread")]
async fn read_only_peer_still_copies_into_its_panel() {
    let base = std::env::temp_dir().join(format!("filink-e2e-ro-{}", Uuid::new_v4()));
    let a_share = base.join("share-a");
    let b_share = base.join("share-b");
    std::fs::create_dir_all(&a_share).unwrap();
    std::fs::create_dir_all(&b_share).unwrap();

    let a = Core::new(base.join("a")).unwrap();
    let b = Core::new(base.join("b")).unwrap();
    a.set_share(a_share.clone(), false).await.unwrap();
    b.set_share(b_share.clone(), true).await.unwrap();
    a.set_alias("E2E-RO-A".into()).await.unwrap();
    b.set_alias("E2E-RO-B".into()).await.unwrap();

    let payload = vec![0x11u8; 64 * 1024];
    std::fs::write(b_share.join("payload.bin"), &payload).unwrap();
    std::fs::write(b_share.join("from-b.bin"), b"x").unwrap();

    a.start().await.unwrap();
    b.start().await.unwrap();

    let a_fp = wait_for_alias(&b, "E2E-RO-A").await;
    let b_fp = wait_for_alias(&a, "E2E-RO-B").await;

    // The read-only-for-peers core can still copy into its own panel folder.
    let a_share_v = local_v(&a_share);
    let dest = tokio::time::timeout(
        Duration::from_secs(30),
        a.download(&b_fp, "/payload.bin", &a_share_v),
    )
    .await
    .expect("download hung")
    .expect("local download into own share must work");
    assert_eq!(dest, local_join(&a_share, "payload.bin"));
    assert_eq!(std::fs::read(a_share.join("payload.bin")).unwrap(), payload);

    // But a peer must be refused.
    let from_b = local_join(&b_share, "from-b.bin");
    let err = b
        .upload(&a_fp, &from_b, "/")
        .await
        .expect_err("peer upload into a read-only share must fail");
    assert!(
        err.to_string().contains("403"),
        "expected 403, got: {err}"
    );
    assert!(!a_share.join("from-b.bin").exists());

    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&base);
}
