//! Utilities for spinning up a prometheus metrics server.

use metrics_exporter_prometheus::{BuildError, Matcher, PrometheusBuilder};
use metrics_process::Collector;
use std::{
    net::{IpAddr, SocketAddr},
    thread::{self, sleep},
    time::Duration,
};
use tracing::info;

/// Start a Prometheus metrics server on the given port.
pub fn init_prometheus_server(addr: IpAddr, metrics_port: u16) -> Result<(), BuildError> {
    let prometheus_addr = SocketAddr::from((addr, metrics_port));
    let builder = PrometheusBuilder::new()
        .with_http_listener(prometheus_addr)
        // Keep these buckets aligned with kona_gossip::Metrics::BLOCK_ARRIVAL_DELAY_SECONDS.
        .set_buckets_for_metric(
            Matcher::Full("kona_node_gossip_block_arrival_delay_seconds".to_owned()),
            &[0.05, 0.1, 0.2, 0.3, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0, 10.0, 30.0],
        )?;

    builder.install()?;

    // Initialise collector for system metrics e.g. CPU, memory, etc.
    let collector = Collector::default();
    collector.describe();

    thread::spawn(move || {
        loop {
            collector.collect();
            sleep(Duration::from_secs(60));
        }
    });

    info!(
        target: "prometheus",
        "Serving metrics at: http://{}",
        prometheus_addr
    );

    Ok(())
}
