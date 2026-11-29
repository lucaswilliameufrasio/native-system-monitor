use crate::remote_write::RemoteWriteStats;
use native_monitor_domain::SystemSnapshot;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::debug;

pub mod remote_write;
pub mod remote_write_client;

const MAX_REQUEST_BYTES: usize = 4 * 1024;
const MAX_ACTIVE_CLIENTS: usize = 4;
const MAX_EXPORTED_DEVICE_SERIES: usize = 128;
const MAX_EXPORTED_CPU_SERIES: usize = 512;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const METRICS_CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

pub async fn serve(
    listener: TcpListener,
    snapshots: watch::Receiver<Arc<SystemSnapshot>>,
    mut shutdown: watch::Receiver<bool>,
    enabled_families: Vec<String>,
    remote_write_stats: Arc<RemoteWriteStats>,
) -> io::Result<()> {
    let mut clients = JoinSet::new();
    let enabled_families = Arc::new(enabled_families);

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            result = clients.join_next(), if !clients.is_empty() => {
                if let Some(Err(error)) = result {
                    debug!(%error, "metrics scrape task failed");
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                if !peer.ip().is_loopback() {
                    debug!(%peer, "rejected non-loopback metrics client");
                    continue;
                }
                if clients.len() >= MAX_ACTIVE_CLIENTS {
                    drop(stream);
                    continue;
                }
                let snapshots = snapshots.clone();
                let enabled_families = Arc::clone(&enabled_families);
                let remote_write_stats = Arc::clone(&remote_write_stats);
                clients.spawn(async move {
                    match timeout(
                        REQUEST_TIMEOUT,
                        handle_client(stream, snapshots, enabled_families, remote_write_stats),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => debug!(%peer, %error, "metrics scrape failed"),
                        Err(_) => debug!(%peer, "metrics scrape timed out"),
                    }
                });
            }
        }
    }

    while clients.join_next().await.is_some() {}
    Ok(())
}

async fn handle_client(
    mut stream: TcpStream,
    snapshots: watch::Receiver<Arc<SystemSnapshot>>,
    enabled_families: Arc<Vec<String>>,
    remote_write_stats: Arc<RemoteWriteStats>,
) -> io::Result<()> {
    let mut request = Vec::with_capacity(512);
    let mut chunk = [0_u8; 512];

    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        if request.len() + read > MAX_REQUEST_BYTES {
            return write_response(
                stream,
                431,
                "Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "request headers too large\n",
            )
            .await;
        }
        request.extend_from_slice(&chunk[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }

    let Some(request_line) = request.split(|byte| *byte == b'\n').next() else {
        return write_response(
            stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "malformed request\n",
        )
        .await;
    };
    let request_line = std::str::from_utf8(request_line)
        .unwrap_or_default()
        .trim_end_matches('\r');
    let mut parts = request_line.split_ascii_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();

    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") || parts.next().is_some() {
        return write_response(
            stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "malformed request line\n",
        )
        .await;
    }
    if method != "GET" {
        return write_response(
            stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            "only GET is supported\n",
        )
        .await;
    }
    if path != "/metrics" {
        return write_response(
            stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "not found\n",
        )
        .await;
    }

    let snapshot = snapshots.borrow().clone();
    let body = render_prometheus_with_stats(&snapshot, &enabled_families, &remote_write_stats);
    write_response(stream, 200, "OK", METRICS_CONTENT_TYPE, &body).await
}

async fn write_response(
    mut stream: TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

pub fn render_prometheus(snapshot: &SystemSnapshot) -> String {
    render_prometheus_for_families(snapshot, &[])
}

fn render_prometheus_for_families(snapshot: &SystemSnapshot, enabled: &[String]) -> String {
    render_prometheus_with_stats(snapshot, enabled, &RemoteWriteStats::new(false))
}

fn render_prometheus_with_stats(
    snapshot: &SystemSnapshot,
    enabled: &[String],
    remote_write_stats: &RemoteWriteStats,
) -> String {
    let mut output = String::with_capacity(2_048);
    for (name, unit, help) in METRIC_FAMILIES {
        let _ = writeln!(output, "# HELP {name} {help}");
        let metric_type = if name.ends_with("_total") {
            "counter"
        } else {
            "gauge"
        };
        let _ = writeln!(output, "# TYPE {name} {metric_type}");
        if let Some(unit) = unit {
            let _ = writeln!(output, "# UNIT {name} {unit}");
        }
    }
    let _ = writeln_metric(
        &mut output,
        "native_monitor_build_info",
        &[
            ("os", std::env::consts::OS),
            ("version", env!("CARGO_PKG_VERSION")),
        ],
        Some(1.0),
    );
    let _ = writeln_metric(&mut output, "native_monitor_exporter_up", &[], Some(1.0));
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_enabled",
        &[],
        Some(if remote_write_stats.enabled() {
            1.0
        } else {
            0.0
        }),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_sent_batches_total",
        &[],
        Some(remote_write_stats.sent_batches_total() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_retried_batches_total",
        &[],
        Some(remote_write_stats.retried_batches_total() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_rejected_batches_total",
        &[],
        Some(remote_write_stats.rejected_batches_total() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_dropped_batches_total",
        &[],
        Some(remote_write_stats.dropped_batches_total() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_queue_batches",
        &[],
        Some(remote_write_stats.queue_batches() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_queue_bytes",
        &[],
        Some(remote_write_stats.queue_bytes() as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_remote_write_last_success_timestamp_seconds",
        &[],
        remote_write_stats.last_success_timestamp_seconds(),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_snapshot_timestamp_seconds",
        &[],
        (snapshot.captured_at_unix_ms > 0).then_some(snapshot.captured_at_unix_ms as f64 / 1_000.0),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_cpu_utilization_ratio",
        &[],
        snapshot
            .cpu
            .total_usage_percent
            .map(|value| f64::from(value.clamp(0.0, 100.0)) / 100.0),
    );
    for (index, usage) in snapshot
        .cpu
        .per_core_usage_percent
        .iter()
        .take(MAX_EXPORTED_CPU_SERIES)
        .enumerate()
    {
        let alias = format!("cpu{index}");
        let _ = writeln_metric(
            &mut output,
            "native_monitor_cpu_core_utilization_ratio",
            &[("cpu", alias.as_str())],
            Some(f64::from(usage.clamp(0.0, 100.0)) / 100.0),
        );
    }
    let _ = writeln_metric(
        &mut output,
        "native_monitor_memory_total_bytes",
        &[],
        snapshot.memory.total_bytes.map(|value| value as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_memory_used_bytes",
        &[],
        snapshot.memory.used_bytes.map(|value| value as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_memory_swap_total_bytes",
        &[],
        snapshot.memory.swap_total_bytes.map(|value| value as f64),
    );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_memory_swap_used_bytes",
        &[],
        snapshot.memory.swap_used_bytes.map(|value| value as f64),
    );

    for (collector, status) in [
        ("cpu", snapshot.cpu.status),
        ("memory", snapshot.memory.status),
        ("block_device_io", snapshot.block_device_io_status),
        ("gpu", snapshot.gpu_status),
        ("battery", snapshot.battery_status),
    ] {
        let healthy = matches!(status, native_monitor_domain::MetricStatus::Ok);
        let _ = writeln_metric(
            &mut output,
            "native_monitor_collector_up",
            &[("collector", collector)],
            Some(if healthy { 1.0 } else { 0.0 }),
        );
    }

    for (index, device) in snapshot
        .block_devices
        .iter()
        .take(MAX_EXPORTED_DEVICE_SERIES)
        .enumerate()
    {
        let alias = format!("block{index}");
        let labels = [("device", alias.as_str())];
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_read_bytes_per_second",
            &labels,
            device.read_bytes_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_written_bytes_per_second",
            &labels,
            device.write_bytes_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_read_operations_per_second",
            &labels,
            device.read_operations_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_write_operations_per_second",
            &labels,
            device.write_operations_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_busy_ratio",
            &labels,
            device
                .busy_percent
                .map(|value| value.clamp(0.0, 100.0) / 100.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_read_latency_seconds",
            &labels,
            device.read_latency_ms.map(|value| value / 1_000.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_disk_write_latency_seconds",
            &labels,
            device.write_latency_ms.map(|value| value / 1_000.0),
        );
    }

    for (index, volume) in snapshot
        .volumes
        .iter()
        .take(MAX_EXPORTED_DEVICE_SERIES)
        .enumerate()
    {
        let alias = format!("volume{index}");
        let labels = [("volume", alias.as_str())];
        let _ = writeln_metric(
            &mut output,
            "native_monitor_volume_total_bytes",
            &labels,
            volume.total_bytes.map(|value| value as f64),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_volume_available_bytes",
            &labels,
            volume.available_bytes.map(|value| value as f64),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_volume_read_bytes_per_second",
            &labels,
            volume.read_bytes_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_volume_written_bytes_per_second",
            &labels,
            volume.write_bytes_per_second,
        );
    }

    for (index, interface) in snapshot
        .network_interfaces
        .iter()
        .take(MAX_EXPORTED_DEVICE_SERIES)
        .enumerate()
    {
        let alias = format!("interface{index}");
        let labels = [("interface", alias.as_str())];
        let _ = writeln_metric(
            &mut output,
            "native_monitor_network_received_bytes_per_second",
            &labels,
            interface.received_bytes_per_second,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_network_transmitted_bytes_per_second",
            &labels,
            interface.transmitted_bytes_per_second,
        );
    }

    for (index, gpu) in snapshot
        .gpus
        .iter()
        .take(MAX_EXPORTED_DEVICE_SERIES)
        .enumerate()
    {
        let alias = format!("gpu{index}");
        let labels = [("gpu", alias.as_str())];
        let _ = writeln_metric(
            &mut output,
            "native_monitor_gpu_utilization_ratio",
            &labels,
            gpu.utilization_percent
                .map(|value| f64::from(value.clamp(0.0, 100.0)) / 100.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_gpu_memory_used_bytes",
            &labels,
            gpu.memory_used_bytes.map(|value| value as f64),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_gpu_memory_total_bytes",
            &labels,
            gpu.memory_total_bytes.map(|value| value as f64),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_gpu_temperature_celsius",
            &labels,
            gpu.temperature_celsius.map(f64::from),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_gpu_power_watts",
            &labels,
            gpu.power_watts,
        );
    }

    for (index, battery) in snapshot
        .batteries
        .iter()
        .take(MAX_EXPORTED_DEVICE_SERIES)
        .enumerate()
    {
        let alias = format!("battery{index}");
        let labels = [("battery", alias.as_str())];
        let _ = writeln_metric(
            &mut output,
            "native_monitor_battery_charge_ratio",
            &labels,
            battery
                .capacity_percent
                .map(|value| f64::from(value) / 100.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_battery_temperature_celsius",
            &labels,
            battery.temperature_celsius,
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_battery_energy_now_joules",
            &labels,
            battery.energy_now_wh.map(|value| value * 3_600.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_battery_energy_full_joules",
            &labels,
            battery.energy_full_wh.map(|value| value * 3_600.0),
        );
        let _ = writeln_metric(
            &mut output,
            "native_monitor_battery_cycle_count",
            &labels,
            battery.cycle_count.map(f64::from),
        );
    }

    let truncated_series = snapshot
        .cpu
        .per_core_usage_percent
        .len()
        .saturating_sub(MAX_EXPORTED_CPU_SERIES)
        .saturating_add(
            snapshot
                .block_devices
                .len()
                .saturating_sub(MAX_EXPORTED_DEVICE_SERIES),
        )
        .saturating_add(
            snapshot
                .volumes
                .len()
                .saturating_sub(MAX_EXPORTED_DEVICE_SERIES),
        )
        .saturating_add(
            snapshot
                .network_interfaces
                .len()
                .saturating_sub(MAX_EXPORTED_DEVICE_SERIES),
        )
        .saturating_add(
            snapshot
                .gpus
                .len()
                .saturating_sub(MAX_EXPORTED_DEVICE_SERIES),
        )
        .saturating_add(
            snapshot
                .batteries
                .len()
                .saturating_sub(MAX_EXPORTED_DEVICE_SERIES),
        );
    let _ = writeln_metric(
        &mut output,
        "native_monitor_exporter_truncated_series",
        &[],
        (truncated_series > 0).then_some(truncated_series as f64),
    );

    output.push_str("# EOF\n");
    if enabled.is_empty() {
        return output;
    }

    let mut filtered = String::with_capacity(output.len());
    for line in output.lines() {
        if line == "# EOF" {
            filtered.push_str(line);
            filtered.push('\n');
            continue;
        }
        let metric_name = line
            .strip_prefix("# HELP ")
            .or_else(|| line.strip_prefix("# TYPE "))
            .or_else(|| line.strip_prefix("# UNIT "))
            .unwrap_or_else(|| line.split(['{', ' ']).next().unwrap_or_default());
        let Some(family) = metric_family(metric_name) else {
            continue;
        };
        if family == "health" || enabled.iter().any(|candidate| candidate == family) {
            filtered.push_str(line);
            filtered.push('\n');
        }
    }
    filtered
}

fn metric_family(name: &str) -> Option<&'static str> {
    if name.starts_with("native_monitor_cpu_") {
        Some("cpu")
    } else if name.starts_with("native_monitor_memory_") {
        Some("memory")
    } else if name.starts_with("native_monitor_disk_") || name.starts_with("native_monitor_volume_")
    {
        Some("storage")
    } else if name.starts_with("native_monitor_network_") {
        Some("network")
    } else if name.starts_with("native_monitor_gpu_") {
        Some("gpu")
    } else if name.starts_with("native_monitor_battery_") {
        Some("battery")
    } else if name == "native_monitor_snapshot_timestamp_seconds"
        || name == "native_monitor_build_info"
        || name == "native_monitor_exporter_up"
        || name == "native_monitor_collector_up"
        || name == "native_monitor_exporter_truncated_series"
        || name.starts_with("native_monitor_remote_write_")
    {
        Some("health")
    } else {
        None
    }
}

use std::fmt::Write;

const METRIC_FAMILIES: [(&str, Option<&str>, &str); 42] = [
    (
        "native_monitor_build_info",
        None,
        "Build version information for the native monitor agent.",
    ),
    (
        "native_monitor_exporter_up",
        None,
        "Whether the local exporter is serving this metrics snapshot.",
    ),
    (
        "native_monitor_remote_write_enabled",
        None,
        "Whether Remote Write delivery is enabled.",
    ),
    (
        "native_monitor_remote_write_sent_batches_total",
        None,
        "Remote Write batches accepted by the receiver.",
    ),
    (
        "native_monitor_remote_write_retried_batches_total",
        None,
        "Remote Write retryable delivery attempts.",
    ),
    (
        "native_monitor_remote_write_rejected_batches_total",
        None,
        "Remote Write batches discarded after permanent HTTP errors.",
    ),
    (
        "native_monitor_remote_write_dropped_batches_total",
        None,
        "Newest Remote Write batches dropped because the volatile queue was full.",
    ),
    (
        "native_monitor_remote_write_queue_batches",
        None,
        "Batches currently waiting in the volatile Remote Write queue.",
    ),
    (
        "native_monitor_remote_write_queue_bytes",
        Some("bytes"),
        "Compressed bytes currently waiting in the volatile Remote Write queue.",
    ),
    (
        "native_monitor_remote_write_last_success_timestamp_seconds",
        Some("seconds"),
        "Unix timestamp of the latest successful Remote Write response.",
    ),
    (
        "native_monitor_snapshot_timestamp_seconds",
        Some("seconds"),
        "Unix timestamp of the snapshot used for this scrape.",
    ),
    (
        "native_monitor_cpu_utilization_ratio",
        None,
        "Fraction of total CPU capacity currently in use.",
    ),
    (
        "native_monitor_cpu_core_utilization_ratio",
        None,
        "Fraction of an individual logical CPU capacity in use.",
    ),
    (
        "native_monitor_memory_total_bytes",
        Some("bytes"),
        "Total physical memory in bytes.",
    ),
    (
        "native_monitor_memory_used_bytes",
        Some("bytes"),
        "Used physical memory in bytes.",
    ),
    (
        "native_monitor_memory_swap_total_bytes",
        Some("bytes"),
        "Total configured swap space in bytes.",
    ),
    (
        "native_monitor_memory_swap_used_bytes",
        Some("bytes"),
        "Used swap space in bytes.",
    ),
    (
        "native_monitor_collector_up",
        None,
        "Whether a collector reported a successful sample.",
    ),
    (
        "native_monitor_exporter_truncated_series",
        None,
        "Number of metric series omitted to enforce exporter cardinality limits.",
    ),
    (
        "native_monitor_disk_read_bytes_per_second",
        Some("bytes"),
        "Physical block-device read throughput in bytes per second.",
    ),
    (
        "native_monitor_disk_written_bytes_per_second",
        Some("bytes"),
        "Physical block-device write throughput in bytes per second.",
    ),
    (
        "native_monitor_disk_read_operations_per_second",
        None,
        "Physical block-device read operations per second.",
    ),
    (
        "native_monitor_disk_write_operations_per_second",
        None,
        "Physical block-device write operations per second.",
    ),
    (
        "native_monitor_disk_busy_ratio",
        None,
        "Fraction of the sample interval with block-device I/O in progress.",
    ),
    (
        "native_monitor_disk_read_latency_seconds",
        Some("seconds"),
        "Mean time per completed physical block-device read operation.",
    ),
    (
        "native_monitor_disk_write_latency_seconds",
        Some("seconds"),
        "Mean time per completed physical block-device write operation.",
    ),
    (
        "native_monitor_volume_total_bytes",
        Some("bytes"),
        "Total capacity of a mounted volume in bytes.",
    ),
    (
        "native_monitor_volume_available_bytes",
        Some("bytes"),
        "Available capacity of a mounted volume in bytes.",
    ),
    (
        "native_monitor_volume_read_bytes_per_second",
        Some("bytes"),
        "Mounted-volume read throughput in bytes per second.",
    ),
    (
        "native_monitor_volume_written_bytes_per_second",
        Some("bytes"),
        "Mounted-volume write throughput in bytes per second.",
    ),
    (
        "native_monitor_network_received_bytes_per_second",
        Some("bytes"),
        "Interface receive throughput in bytes per second.",
    ),
    (
        "native_monitor_network_transmitted_bytes_per_second",
        Some("bytes"),
        "Interface transmit throughput in bytes per second.",
    ),
    (
        "native_monitor_gpu_utilization_ratio",
        None,
        "Fraction of reported GPU utilization capacity in use.",
    ),
    (
        "native_monitor_gpu_memory_used_bytes",
        Some("bytes"),
        "GPU memory reported as used in bytes.",
    ),
    (
        "native_monitor_gpu_memory_total_bytes",
        Some("bytes"),
        "GPU memory reported as total in bytes.",
    ),
    (
        "native_monitor_gpu_temperature_celsius",
        Some("celsius"),
        "GPU temperature reported by the driver.",
    ),
    (
        "native_monitor_gpu_power_watts",
        Some("watts"),
        "GPU power reported by the driver.",
    ),
    (
        "native_monitor_battery_charge_ratio",
        None,
        "Battery charge level reported by the operating system.",
    ),
    (
        "native_monitor_battery_temperature_celsius",
        Some("celsius"),
        "Battery temperature reported by the operating system.",
    ),
    (
        "native_monitor_battery_energy_now_joules",
        Some("joules"),
        "Current battery energy, converted from reported watt-hours.",
    ),
    (
        "native_monitor_battery_energy_full_joules",
        Some("joules"),
        "Full battery energy, converted from reported watt-hours.",
    ),
    (
        "native_monitor_battery_cycle_count",
        None,
        "Battery cycle count reported by the operating system.",
    ),
];

fn writeln_metric(
    output: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    value: Option<f64>,
) -> io::Result<()> {
    let Some(value) = value.filter(|value| value.is_finite()) else {
        return Ok(());
    };
    write!(output, "{name}").map_err(io::Error::other)?;
    if !labels.is_empty() {
        write!(output, "{{").map_err(io::Error::other)?;
        for (index, (key, label_value)) in labels.iter().enumerate() {
            if index > 0 {
                write!(output, ",").map_err(io::Error::other)?;
            }
            write!(output, "{key}=\"{}\"", escape_label(label_value)).map_err(io::Error::other)?;
        }
        write!(output, "}}").map_err(io::Error::other)?;
    }
    writeln!(output, " {value}").map_err(io::Error::other)
}

fn escape_label(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            _ => escaped.push(character),
        }
    }
    escaped
}

pub async fn bind_loopback(address: SocketAddr) -> io::Result<TcpListener> {
    if !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Prometheus listener must bind to a loopback address",
        ));
    }
    TcpListener::bind(address).await
}

#[cfg(test)]
mod tests {
    use super::{bind_loopback, render_prometheus, render_prometheus_for_families, serve};
    use crate::remote_write::RemoteWriteStats;
    use native_monitor_domain::{
        BatteryMetrics, BlockDeviceMetrics, CpuMetrics, MetricStatus, NetworkInterfaceMetrics,
        SystemSnapshot,
    };
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::watch;

    #[test]
    fn renders_supported_metrics_and_omits_absent_values_and_private_names() {
        let mut snapshot = SystemSnapshot::starting();
        snapshot.captured_at_unix_ms = 1_750_000_000_000;
        snapshot.cpu = CpuMetrics {
            total_usage_percent: Some(25.0),
            per_core_usage_percent: Vec::new(),
            status: MetricStatus::Ok,
        };
        snapshot.block_devices.push(BlockDeviceMetrics {
            id: "8:0".to_owned(),
            name: "disk-with-serial-secret".to_owned(),
            read_bytes_per_second: Some(1_024.0),
            write_bytes_per_second: None,
            read_operations_per_second: Some(2.0),
            write_operations_per_second: None,
            read_latency_ms: None,
            write_latency_ms: None,
            busy_percent: Some(50.0),
        });
        snapshot.network_interfaces.push(NetworkInterfaceMetrics {
            name: "wlan0".to_owned(),
            kind: native_monitor_domain::NetworkInterfaceKind::Unknown,
            received_bytes_per_second: Some(3.0),
            transmitted_bytes_per_second: None,
        });
        snapshot.batteries.push(BatteryMetrics {
            id: "BAT0".to_owned(),
            model: Some("private-model-name".to_owned()),
            status: Some("Discharging".to_owned()),
            capacity_percent: Some(75),
            energy_now_wh: None,
            energy_full_wh: None,
            power_watts: None,
            temperature_celsius: None,
            cycle_count: None,
        });

        let output = render_prometheus(&snapshot);

        assert!(output.contains("native_monitor_cpu_utilization_ratio 0.25"));
        assert!(output.contains("native_monitor_build_info{os=\""));
        assert!(output.contains(&format!("version=\"{}\"}} 1", env!("CARGO_PKG_VERSION"))));
        assert!(output.contains("native_monitor_exporter_up 1"));
        assert!(output.contains("# TYPE native_monitor_remote_write_sent_batches_total counter"));
        assert!(output.contains("native_monitor_remote_write_enabled 0"));
        assert!(
            output.contains("native_monitor_disk_read_bytes_per_second{device=\"block0\"} 1024")
        );
        assert!(output.contains("native_monitor_disk_busy_ratio{device=\"block0\"} 0.5"));
        assert!(
            !output
                .lines()
                .any(|line| { line.starts_with("native_monitor_disk_written_bytes_per_second{") })
        );
        assert!(output.contains("interface=\"interface0\""));
        assert!(output.contains("native_monitor_battery_charge_ratio{battery=\"battery0\"} 0.75"));
        assert!(!output.lines().any(|line| {
            line.starts_with("native_monitor_battery_temperature_celsius{battery=")
        }));
        assert!(!output.contains("disk-with-serial-secret"));
        assert!(!output.contains("wlan0"));
        assert!(!output.contains("private-model-name"));
    }

    #[test]
    fn caps_per_device_series_and_reports_the_omitted_count() {
        let mut snapshot = SystemSnapshot::starting();
        let device = BlockDeviceMetrics {
            id: "8:0".to_owned(),
            name: "device".to_owned(),
            read_bytes_per_second: Some(1.0),
            write_bytes_per_second: None,
            read_operations_per_second: None,
            write_operations_per_second: None,
            read_latency_ms: None,
            write_latency_ms: None,
            busy_percent: None,
        };
        snapshot.block_devices = vec![device; 129];

        let output = render_prometheus(&snapshot);
        let exported_read_series = output
            .lines()
            .filter(|line| line.starts_with("native_monitor_disk_read_bytes_per_second{"))
            .count();

        assert_eq!(exported_read_series, 128);
        assert!(output.contains("native_monitor_exporter_truncated_series 1"));
    }

    #[test]
    fn filters_metric_families_without_dropping_health_metrics() {
        let mut snapshot = SystemSnapshot::starting();
        snapshot.cpu.total_usage_percent = Some(40.0);
        snapshot.memory.total_bytes = Some(1_024);
        let enabled = vec!["cpu".to_owned()];

        let output = render_prometheus_for_families(&snapshot, &enabled);

        assert!(output.contains("# TYPE native_monitor_cpu_utilization_ratio gauge"));
        assert!(output.contains("native_monitor_cpu_utilization_ratio 0.4"));
        assert!(output.contains("native_monitor_collector_up{collector=\"cpu\"}"));
        assert!(!output.contains("native_monitor_memory_total_bytes"));
        assert!(output.ends_with("# EOF\n"));
    }

    #[tokio::test]
    async fn serves_metrics_over_loopback_and_closes_gracefully() {
        let listener = bind_loopback(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind ephemeral loopback listener");
        let address = listener.local_addr().expect("read listener address");
        let (snapshot_sender, snapshot_receiver) =
            watch::channel(Arc::new(SystemSnapshot::starting()));
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let server = tokio::spawn(serve(
            listener,
            snapshot_receiver,
            shutdown_receiver,
            Vec::new(),
            Arc::new(RemoteWriteStats::new(false)),
        ));

        let mut client = TcpStream::connect(address)
            .await
            .expect("connect scrape client");
        client
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("send scrape request");
        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .await
            .expect("read scrape response");
        let response = String::from_utf8(response).expect("response is UTF-8");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Content-Type: application/openmetrics-text; version=1.0.0"));
        assert!(response.contains("native_monitor_collector_up{collector=\"cpu\"} 0"));
        assert!(response.contains("# EOF\n"));

        let mut not_found_client = TcpStream::connect(address)
            .await
            .expect("connect invalid-path client");
        not_found_client
            .write_all(b"GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("send invalid-path request");
        let mut not_found_response = Vec::new();
        not_found_client
            .read_to_end(&mut not_found_response)
            .await
            .expect("read invalid-path response");
        assert!(not_found_response.starts_with(b"HTTP/1.1 404 Not Found\r\n"));

        let mut oversized_client = TcpStream::connect(address)
            .await
            .expect("connect oversized-header client");
        let mut oversized_header = b"GET /metrics HTTP/1.1\r\nX-Fill: ".to_vec();
        oversized_header.resize(super::MAX_REQUEST_BYTES + 1, b'a');
        oversized_client
            .write_all(&oversized_header)
            .await
            .expect("send oversized header");
        oversized_client
            .shutdown()
            .await
            .expect("finish oversized request stream");
        let mut oversized_response = Vec::new();
        oversized_client
            .read_to_end(&mut oversized_response)
            .await
            .expect("read oversized-header response");
        assert!(
            oversized_response.starts_with(b"HTTP/1.1 431 Request Header Fields Too Large\r\n")
        );

        shutdown_sender
            .send(true)
            .expect("signal exporter shutdown");
        server
            .await
            .expect("join exporter task")
            .expect("exporter stops cleanly");
        drop(snapshot_sender);
    }

    #[tokio::test]
    async fn refuses_to_bind_on_non_loopback_addresses() {
        let address = SocketAddr::from(([0, 0, 0, 0], 9464));
        let error = bind_loopback(address)
            .await
            .expect_err("non-loopback listener must be refused");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
