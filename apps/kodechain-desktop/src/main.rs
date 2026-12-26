use eframe::egui;
use kdc_control::compose::ObserverConsensus;
use kdc_control::events::{EventReceiver, OperationEvent, Phase};
use kdc_control::install::{docker_platform, InstallRequest};
use kdc_control::monitor::install_and_monitor;
use kdc_control::seeds::{
    fetch_verified_manifest_with_mirrors_and_cache, local_chain_profile, parse_manifest_mirrors,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Network {
    Mainnet,
    Testnet,
    Localnet,
}

impl Network {
    fn value(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
            Self::Localnet => "localnet",
        }
    }
}

struct DesktopApp {
    runtime: Arc<Runtime>,
    network: Network,
    consensus: ObserverConsensus,
    data_dir: String,
    data_dir_customized: bool,
    image_digest: String,
    seeds: String,
    local_network_id: String,
    local_chain_id: String,
    local_genesis_hash: String,
    manifest_url: String,
    trust_root_hex: String,
    memory_limit: String,
    cpu_limit: String,
    host_port: String,
    minimum_disk_gib: String,
    existing_api_url: String,
    monitor_existing_mode: bool,
    receiver: Option<EventReceiver>,
    log: Vec<OperationEvent>,
    busy: bool,
    error: Option<String>,
    installed_api: Option<String>,
    cancellation: Option<CancellationToken>,
}

impl DesktopApp {
    fn new() -> Self {
        let base = dirs_path().join("KodeChain");
        let existing_api_url = std::env::var("KDC_OBSERVER_API").unwrap_or_default();
        let mut app = Self {
            runtime: Arc::new(Runtime::new().expect("Tokio runtime")),
            network: Network::Testnet,
            consensus: ObserverConsensus::Dpos,
            data_dir: base.join("data/testnet/dpos").display().to_string(),
            data_dir_customized: false,
            image_digest: std::env::var("KDC_ENGINE_IMAGE_DIGEST").unwrap_or_default(),
            seeds: std::env::var("KDC_P2P_SEEDS").unwrap_or_default(),
            local_network_id: "KDC_NETWORK_1".into(),
            local_chain_id: "KDC_CHAIN_1".into(),
            local_genesis_hash: String::new(),
            manifest_url: std::env::var("KDC_SEED_MANIFEST_URL").unwrap_or_default(),
            trust_root_hex: option_env!("KDC_SEED_TRUST_KEY_HEX")
                .map(str::to_owned)
                .or_else(|| std::env::var("KDC_SEED_TRUST_KEY_HEX").ok())
                .unwrap_or_default(),
            memory_limit: "4g".into(),
            cpu_limit: "2".into(),
            host_port: "18082".into(),
            minimum_disk_gib: "20".into(),
            existing_api_url,
            monitor_existing_mode: false,
            receiver: None,
            log: Vec::new(),
            busy: false,
            error: None,
            installed_api: None,
            cancellation: None,
        };
        if !app.existing_api_url.trim().is_empty() {
            app.start_monitor_existing();
        }
        app
    }

    fn start_monitor_existing(&mut self) {
        self.error = None;
        let api_url = self
            .existing_api_url
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let is_loopback_http = ["http://localhost", "http://127.0.0.1", "http://[::1]"]
            .iter()
            .any(|prefix| {
                api_url == *prefix
                    || api_url
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('/'))
            });
        if !is_loopback_http && !api_url.starts_with("https://") {
            self.error =
                Some("El monitor existente acepta loopback HTTP o un endpoint HTTPS.".into());
            return;
        }

        let (sender, receiver) = kdc_control::events::event_channel();
        let cancellation = CancellationToken::new();
        let cancellation_for_task = cancellation.clone();
        self.cancellation = Some(cancellation);
        self.receiver = Some(receiver);
        self.log.clear();
        self.busy = true;
        self.monitor_existing_mode = true;
        self.installed_api = Some(api_url.clone());
        let runtime = self.runtime.clone();
        let consensus = self.consensus;
        std::thread::spawn(move || {
            let result = runtime.block_on(kdc_control::monitor::monitor_until_synced(
                &api_url,
                consensus,
                None,
                &sender,
                &cancellation_for_task,
            ));
            if let Err(error) = result {
                let phase = if cancellation_for_task.is_cancelled() {
                    Phase::Cancelled
                } else {
                    Phase::Failed
                };
                let message = if cancellation_for_task.is_cancelled() {
                    "Monitorización cancelada por el usuario".to_owned()
                } else {
                    format!("No se pudo validar el observador: {error}")
                };
                let _ = sender.send(OperationEvent::new(Uuid::nil(), phase, message));
            }
        });
    }

    fn start_install(&mut self) {
        self.error = None;
        self.monitor_existing_mode = false;
        let network = self.network.value().to_owned();
        let consensus = self.consensus;
        let host_port = match self.host_port.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.error = Some("El puerto local debe ser un entero entre 1 y 65535.".into());
                return;
            }
        };
        let cpu_limit = match self.cpu_limit.parse::<f32>() {
            Ok(limit) if limit.is_finite() && limit > 0.0 => limit,
            _ => {
                self.error = Some("El límite de CPU debe ser un número positivo.".into());
                return;
            }
        };
        let disk_gib = match self.minimum_disk_gib.parse::<u64>() {
            Ok(gib) if gib > 0 => gib,
            _ => {
                self.error = Some("El espacio mínimo debe ser mayor que cero GiB.".into());
                return;
            }
        };
        let seeds: Vec<String> = self
            .seeds
            .split(',')
            .map(str::trim)
            .filter(|seed| !seed.is_empty())
            .map(str::to_owned)
            .collect();
        let data_dir = PathBuf::from(self.data_dir.trim());
        if data_dir.as_os_str().is_empty() {
            self.error = Some("Selecciona un directorio de datos.".into());
            return;
        }
        if self.network == Network::Localnet && self.image_digest.trim().is_empty() {
            self.error = Some("Falta la referencia OCI fijada por digest (repo@sha256:…).".into());
            return;
        }
        if matches!(self.network, Network::Mainnet | Network::Testnet)
            && (self.manifest_url.trim().is_empty() || self.trust_root_hex.trim().is_empty())
        {
            self.error = Some("Para mainnet/testnet falta el manifiesto firmado o su clave raíz fijada por el release.".into());
            return;
        }
        if self.network == Network::Localnet && seeds.is_empty() {
            self.error =
                Some("No hay seeds P2P. Introduce al menos un enode con PeerID fijado.".into());
            return;
        }
        let expected_identity = if self.network == Network::Localnet {
            match local_chain_profile(
                &self.local_network_id,
                &self.local_chain_id,
                &self.local_genesis_hash,
            ) {
                Ok(profile) => Some(profile),
                Err(error) => {
                    self.error = Some(format!("Identidad local inválida: {error}"));
                    return;
                }
            }
        } else {
            None
        };

        let request = InstallRequest {
            network: network.clone(),
            consensus,
            image_digest: if network == "localnet" {
                self.image_digest.trim().to_owned()
            } else {
                String::new()
            },
            data_dir: data_dir.clone(),
            project_dir: dirs_path()
                .join("KodeChain/observers")
                .join(&network)
                .join(consensus.name().to_ascii_lowercase()),
            seeds: if network == "localnet" {
                seeds
            } else {
                Vec::new()
            },
            expected_identity,
            host_api_port: host_port,
            memory_limit: self.memory_limit.trim().to_owned(),
            cpu_limit,
            minimum_free_disk_bytes: disk_gib.saturating_mul(1024 * 1024 * 1024),
            minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
        };
        let (sender, receiver) = kdc_control::events::event_channel();
        let cancellation = CancellationToken::new();
        let cancellation_for_task = cancellation.clone();
        self.cancellation = Some(cancellation);
        self.receiver = Some(receiver);
        self.log.clear();
        self.busy = true;
        self.installed_api = None;
        let runtime = self.runtime.clone();
        let sender_for_task = sender.clone();
        let manifest_url = self.manifest_url.trim().to_owned();
        let trust_root_hex = self.trust_root_hex.trim().to_owned();
        std::thread::spawn(move || {
            let cancellation_for_report = cancellation_for_task.clone();
            let outer_result = runtime.block_on(async move {
                let mut request = request;
                if request.network != "localnet" {
                    let _ = sender_for_task.send(OperationEvent::new(
                        Uuid::new_v4(),
                        Phase::FetchingSeedManifest,
                        "fetching signed network and image manifest",
                    ));
                    let _ = parse_manifest_mirrors(&manifest_url)?;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_secs();
                    let version_store = dirs_path().join("KodeChain/manifest-versions.json");
                    let cache_path = dirs_path().join("KodeChain/seed-manifest.cache.json");
                    let resolution = tokio::select! {
                        result = fetch_verified_manifest_with_mirrors_and_cache(&manifest_url, &trust_root_hex, now, &version_store, &cache_path) => result?,
                        _ = cancellation_for_task.cancelled() => anyhow::bail!("installation cancelled while fetching the signed manifest"),
                    };
                    if resolution.from_cache {
                        let _ = sender_for_task.send(OperationEvent::new(
                            Uuid::new_v4(),
                            Phase::FetchingSeedManifest,
                            format!(
                                "degraded: mirrors unavailable; using verified local manifest cache (expired_grace={})",
                                resolution.expired_grace
                            ),
                        ));
                    }
                    let manifest = resolution.manifest;
                    let platform = docker_platform().await?;
                    request.image_digest = manifest.image_for(&platform)?.to_owned();
                    let chain_profile =
                        manifest.chain_for(&request.network, request.consensus.name())?;
                    request.expected_identity = Some(chain_profile.clone());
                    request.minimum_memory_bytes = chain_profile.resources.minimum_memory_bytes;
                    request.minimum_free_disk_bytes = request
                        .minimum_free_disk_bytes
                        .max(chain_profile.resources.minimum_free_disk_bytes);
                    request.seeds = manifest
                        .seeds_for(&request.network, request.consensus.name())?
                        .iter()
                        .map(|seed| seed.enode.clone())
                        .collect();
                }
                let result = install_and_monitor(&request, &sender_for_task, &cancellation_for_task).await;
                Ok::<_, anyhow::Error>(result)
            });
            let (result, entered_install_flow) = match outer_result {
                Ok(result) => (result, true),
                Err(error) => (Err(error), false),
            };
            if let Err(error) = result {
                if entered_install_flow {
                    return;
                }
                let _ = sender.send(OperationEvent::new(
                    Uuid::nil(),
                    if cancellation_for_report.is_cancelled() {
                        Phase::Cancelled
                    } else {
                        Phase::Failed
                    },
                    if cancellation_for_report.is_cancelled() {
                        "Installation cancelled by user".to_string()
                    } else {
                        format!("Installation failed: {error}")
                    },
                ));
            }
        });
    }

    fn drain_events(&mut self) {
        let Some(receiver) = &mut self.receiver else {
            return;
        };
        while let Ok(event) = receiver.try_recv() {
            if event.phase == Phase::Failed || event.phase == Phase::Cancelled {
                self.busy = false;
                self.error = Some(event.message.clone());
            }
            if event.phase == Phase::ContainerStarted {
                self.installed_api = event.resource_url.clone();
            }
            if event.phase == Phase::Synced {
                self.busy = false;
                self.cancellation = None;
            }
            if self.log.len() == 500 {
                self.log.remove(0);
            }
            self.log.push(event);
        }
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        egui::CentralPanel::default().show(ctx, |ui| {
            let previous_network = self.network;
            let previous_consensus = self.consensus;
            ui.heading("KodeChain Node");
            ui.label("Instala un observador. La app de escritorio es Rust nativo; el motor queda aislado en Docker.");
            ui.separator();

            ui.heading("Observar nodo existente");
            ui.label("Consulta la API de un observador ya iniciado; no crea ni reinicia contenedores.");
            ui.horizontal(|ui| {
                ui.label("API");
                ui.text_edit_singleline(&mut self.existing_api_url);
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Conectar y verificar sync"))
                    .clicked()
                {
                    self.start_monitor_existing();
                }
            });
            if self.busy && self.monitor_existing_mode {
                ui.spinner();
                ui.label("Verificando API, identidad de observador, peer autenticado y catch-up.");
                if ui.button("Cancelar monitorización").clicked() {
                    if let Some(cancellation) = &self.cancellation {
                        cancellation.cancel();
                    }
                }
            }
            if let Some(event) = self.log.iter().rev().find(|event| event.phase == Phase::Synced) {
                ui.colored_label(egui::Color32::LIGHT_GREEN, format!("SYNCED — {}", event.message));
            }
            let port_forward_lost = self.log.iter().rev().any(|event| {
                event
                    .message
                    .contains("host port-forward to observer is unreachable")
            });
            if port_forward_lost {
                let project_dir = dirs_path()
                    .join("KodeChain/observers")
                    .join(self.network.value())
                    .join(self.consensus.name().to_ascii_lowercase());
                ui.colored_label(
                    egui::Color32::YELLOW,
                    "Port-forward de Docker Desktop perdido tras cambio de red (el contenedor sigue vivo y healthy).",
                );
                if project_dir.join("compose.yaml").exists()
                    && ui
                        .button("Restaurar port-forward (preserva DataDir)")
                        .clicked()
                {
                    let runtime = self.runtime.clone();
                    let dir = project_dir.clone();
                    let result = runtime.block_on(
                        kdc_control::install::recreate_observer_port_forward(&dir),
                    );
                    if let Err(err) = result {
                        self.error = Some(format!("No se pudo restaurar port-forward: {err}"));
                    } else {
                        self.error = None;
                    }
                }
            }
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("Red");
                egui::ComboBox::from_id_salt("network")
                    .selected_text(self.network.value())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.network, Network::Mainnet, "mainnet");
                        ui.selectable_value(&mut self.network, Network::Testnet, "testnet");
                        ui.selectable_value(&mut self.network, Network::Localnet, "localnet");
                    });
                ui.label("Cadena");
                egui::ComboBox::from_id_salt("consensus")
                    .selected_text(self.consensus.name())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.consensus, ObserverConsensus::Dpos, "DPoS");
                        ui.selectable_value(&mut self.consensus, ObserverConsensus::Pbft, "PBFT");
                    });
                ui.label("Rol: observador");
            });
            if !self.data_dir_customized
                && (self.network != previous_network || self.consensus != previous_consensus)
            {
                self.data_dir = dirs_path()
                    .join("KodeChain/data")
                    .join(self.network.value())
                    .join(self.consensus.name().to_ascii_lowercase())
                    .display()
                    .to_string();
            }

            ui.add_space(8.0);
            ui.label("Digest OCI exacto");
            ui.text_edit_singleline(&mut self.image_digest);
            ui.label("Seeds P2P (enode con PeerID fijado, separados por coma)");
            ui.text_edit_multiline(&mut self.seeds);
            if self.network != Network::Localnet {
                ui.label("Manifiesto firmado HTTPS");
                ui.text_edit_singleline(&mut self.manifest_url);
                ui.label("Clave pública raíz fijada por el release (hex)");
                ui.add_enabled(option_env!("KDC_SEED_TRUST_KEY_HEX").is_none(), egui::TextEdit::singleline(&mut self.trust_root_hex));
            } else {
                ui.label("Identidad de la fixture local (no modifica la génesis original)");
                ui.horizontal(|ui| {
                    ui.label("Network ID");
                    ui.text_edit_singleline(&mut self.local_network_id);
                    ui.label("Chain ID");
                    ui.text_edit_singleline(&mut self.local_chain_id);
                });
                ui.label("Hash SHA-256 de la génesis local, 64 hex");
                ui.text_edit_singleline(&mut self.local_genesis_hash);
            }

            ui.add_space(8.0);
            ui.label("Directorio persistente de datos");
            if ui.text_edit_singleline(&mut self.data_dir).changed() {
                self.data_dir_customized = true;
            }
            ui.horizontal(|ui| {
                ui.label("API loopback");
                ui.text_edit_singleline(&mut self.host_port);
                ui.label("RAM contenedor");
                ui.text_edit_singleline(&mut self.memory_limit);
                ui.label("CPU");
                ui.text_edit_singleline(&mut self.cpu_limit);
                ui.label("Espacio libre mínimo GiB");
                ui.text_edit_singleline(&mut self.minimum_disk_gib);
            });

            if self.network != Network::Localnet {
                ui.colored_label(egui::Color32::YELLOW, "El digest fija el contenido; mainnet/testnet también exigen un manifiesto y una raíz de confianza válidos antes de iniciar.");
            }
            if let Some(error) = &self.error {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
            }
            if ui.add_enabled(!self.busy, egui::Button::new("Instalar observador")).clicked() {
                self.start_install();
            }
            if self.busy && !self.monitor_existing_mode {
                ui.spinner();
                ui.label("Instalación en curso. La salud del proceso y la sincronización se muestran por separado.");
                if ui.button("Cancelar y detener contenedor").clicked() {
                    if let Some(cancellation) = &self.cancellation {
                        cancellation.cancel();
                    }
                }
            }
            if let Some(api) = &self.installed_api {
                if self.monitor_existing_mode {
                    ui.label(format!("API del observador existente: {api}"));
                } else {
                    ui.label(format!("API local: {api}"));
                    ui.label("El contenedor se inició; la app todavía debe consultar estado de peer y catch-up antes de marcarlo sincronizado.");
                }
            }
            ui.separator();
            ui.heading("Actividad");
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                for event in self.log.iter().rev() {
                    ui.label(format!("{:?} — {}", event.phase, event.message));
                }
            });
        });
    }
}

fn dirs_path() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(std::env::temp_dir)
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "KodeChain Node",
        options,
        Box::new(|_cc| Ok(Box::new(DesktopApp::new()))),
    )
}
