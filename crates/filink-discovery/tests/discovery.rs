//! Multicast discovery smoke test: two instances on one host must see each
//! other. Uses a non-default port so it cannot interfere with a running app.

use std::time::Duration;

use filink_discovery::{Discovery, DiscoveryConfig};
use filink_protocol::{Capabilities, DeviceInfo, DeviceType, PROTOCOL_VERSION};

fn info(alias: &str, fingerprint: &str, port: u16) -> DeviceInfo {
    DeviceInfo {
        alias: alias.into(),
        version: PROTOCOL_VERSION.into(),
        device_model: Some("test".into()),
        device_type: DeviceType::Headless,
        fingerprint: fingerprint.into(),
        port,
        protocol: "http".into(),
        capabilities: Capabilities::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_instances_find_each_other() {
    let port = 54399;
    let config = DiscoveryConfig {
        port,
        interval: Duration::from_secs(1),
        ttl: Duration::from_secs(10),
        startup_burst: 3,
        ..Default::default()
    };

    let alpha = Discovery::start(info("alpha", "fp-alpha", 53317), config.clone())
        .await
        .expect("alpha discovery");
    let beta = Discovery::start(info("beta", "fp-beta", 53317), config)
        .await
        .expect("beta discovery");

    let mut seen_by_alpha = false;
    let mut seen_by_beta = false;
    for _ in 0..40 {
        seen_by_alpha = alpha
            .snapshot()
            .iter()
            .any(|device| device.info.fingerprint == "fp-beta");
        seen_by_beta = beta
            .snapshot()
            .iter()
            .any(|device| device.info.fingerprint == "fp-alpha");
        if seen_by_alpha && seen_by_beta {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    assert!(seen_by_alpha, "alpha never saw beta");
    assert!(seen_by_beta, "beta never saw alpha");

    // Nobody should discover themselves.
    assert!(alpha
        .snapshot()
        .iter()
        .all(|device| device.info.fingerprint != "fp-alpha"));

    // Stopping says goodbye so the peer table drops us without waiting for
    // the TTL to expire.
    alpha.shutdown().await;
    let mut gone = false;
    for _ in 0..20 {
        if beta
            .snapshot()
            .iter()
            .all(|device| device.info.fingerprint != "fp-alpha")
        {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "alpha remained in beta's table after goodbye");
    beta.shutdown().await;
}
