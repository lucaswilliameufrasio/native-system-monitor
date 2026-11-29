use crate::{MetricHistory, ProcessMetrics};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetricStatus {
    Ok,
    WarmingUp,
    Unsupported,
    TemporarilyUnavailable,
    Error,
}

impl MetricStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::WarmingUp => "warming_up",
            Self::Unsupported => "unsupported",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CpuMetrics {
    pub total_usage_percent: Option<f32>,
    pub per_core_usage_percent: Vec<f32>,
    pub status: MetricStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryMetrics {
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub status: MetricStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VolumeMetrics {
    pub mount_point: String,
    pub file_system: String,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub read_bytes_per_second: Option<f64>,
    pub write_bytes_per_second: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NetworkInterfaceKind {
    #[default]
    Unknown,
    Loopback,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NetworkInterfaceMetrics {
    pub name: String,
    pub kind: NetworkInterfaceKind,
    pub received_bytes_per_second: Option<f64>,
    pub transmitted_bytes_per_second: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockDeviceMetrics {
    pub id: String,
    pub name: String,
    pub read_bytes_per_second: Option<f64>,
    pub write_bytes_per_second: Option<f64>,
    pub read_operations_per_second: Option<f64>,
    pub write_operations_per_second: Option<f64>,
    pub read_latency_ms: Option<f64>,
    pub write_latency_ms: Option<f64>,
    pub busy_percent: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuMetrics {
    pub id: String,
    pub name: String,
    pub utilization_percent: Option<f32>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub temperature_celsius: Option<u32>,
    pub graphics_clock_mhz: Option<u32>,
    pub memory_clock_mhz: Option<u32>,
    pub power_watts: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BatteryMetrics {
    pub id: String,
    pub model: Option<String>,
    pub status: Option<String>,
    pub capacity_percent: Option<u8>,
    pub energy_now_wh: Option<f64>,
    pub energy_full_wh: Option<f64>,
    pub power_watts: Option<f64>,
    pub temperature_celsius: Option<f64>,
    pub cycle_count: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SystemSnapshot {
    pub captured_at_unix_ms: u64,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub volumes: Vec<VolumeMetrics>,
    pub network_interfaces: Vec<NetworkInterfaceMetrics>,
    pub block_devices: Vec<BlockDeviceMetrics>,
    pub block_device_io_status: MetricStatus,
    pub gpus: Vec<GpuMetrics>,
    pub gpu_status: MetricStatus,
    pub batteries: Vec<BatteryMetrics>,
    pub battery_status: MetricStatus,
    pub processes: Vec<ProcessMetrics>,
    pub cpu_history_percent: Vec<f32>,
    pub memory_history_percent: Vec<f32>,
    pub collection_status: String,
    pub slowdown_sentence: String,
    pub slowdown_menu_label: String,
    pub slowdown_sentence_en: String,
    pub slowdown_menu_label_en: String,
}

impl SystemSnapshot {
    pub fn starting() -> Self {
        Self {
            captured_at_unix_ms: 0,
            cpu: CpuMetrics {
                total_usage_percent: None,
                per_core_usage_percent: Vec::new(),
                status: MetricStatus::WarmingUp,
            },
            memory: MemoryMetrics {
                total_bytes: None,
                used_bytes: None,
                swap_total_bytes: None,
                swap_used_bytes: None,
                status: MetricStatus::WarmingUp,
            },
            volumes: Vec::new(),
            network_interfaces: Vec::new(),
            block_devices: Vec::new(),
            block_device_io_status: MetricStatus::WarmingUp,
            gpus: Vec::new(),
            gpu_status: MetricStatus::WarmingUp,
            batteries: Vec::new(),
            battery_status: MetricStatus::WarmingUp,
            processes: Vec::new(),
            cpu_history_percent: Vec::new(),
            memory_history_percent: Vec::new(),
            collection_status: "starting".to_owned(),
            slowdown_sentence: "Ainda medindo a CPU. A frase aparece na próxima amostra."
                .to_owned(),
            slowdown_menu_label: "Medindo".to_owned(),
            slowdown_sentence_en: "Still measuring CPU. The sentence appears on the next sample."
                .to_owned(),
            slowdown_menu_label_en: "Measuring".to_owned(),
        }
    }

    pub fn unavailable(reason: String) -> Self {
        let mut snapshot = Self::starting();
        snapshot.cpu.status = MetricStatus::Error;
        snapshot.memory.status = MetricStatus::Error;
        snapshot.collection_status = reason;
        snapshot.slowdown_sentence =
            "A coleta falhou, então não dá para dizer o que está pesando.".to_owned();
        snapshot.slowdown_menu_label = "Sem coleta".to_owned();
        snapshot.slowdown_sentence_en =
            "Collection failed, so there is no way to say what is heavy.".to_owned();
        snapshot.slowdown_menu_label_en = "No sample".to_owned();
        snapshot
    }

    pub fn add_history(&mut self, cpu: &MetricHistory, memory: &MetricHistory) {
        self.cpu_history_percent = cpu.values();
        self.memory_history_percent = memory.values();
    }
}
