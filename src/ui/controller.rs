//! Background LIFX LAN discovery and live connection management for the UI.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::runtime::Handle;

use crate::engine::RenderEngineHandle;
use crate::lifx::{
    DEFAULT_SOURCE_ID, DiscoveredDevice, DiscoveryConfig, PacerHandle, SwitchableTransportHandle,
    discover_devices, select_primary_device,
};

/// Current LIFX hardware connection status displayed in the UI header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Discovery scan or unicast probe is in progress.
    Searching,
    /// Connected to a discovered LIFX device and streaming UDP frames.
    Connected(DiscoveredDevice),
    /// Connected by raw IP/port without metadata response (unicast fallback).
    ConnectedUnicast { addr: SocketAddr },
    /// No device attached; UI and engine continue running in offline preview mode.
    Disconnected,
    /// Last discovery or connection attempt failed.
    Error(String),
}

/// Thread-safe snapshot of discovery results and current connection status.
#[derive(Debug, Clone)]
pub struct DeviceControllerState {
    pub status: ConnectionState,
    pub discovered: Vec<DiscoveredDevice>,
    pub target_ip_hint: Option<IpAddr>,
    pub lifx_port: u16,
}

/// Non-blocking controller bridging the synchronous `egui` thread with async LIFX discovery
/// and [`SwitchableTransportHandle`].
#[derive(Debug, Clone)]
pub struct DeviceController {
    runtime: Handle,
    pacer: PacerHandle,
    transport: SwitchableTransportHandle,
    engine: RenderEngineHandle,
    state: Arc<Mutex<DeviceControllerState>>,
}

impl DeviceController {
    /// Creates a new [`DeviceController`] wired to the live pacer and render engine.
    #[must_use]
    pub fn new(
        runtime: Handle,
        pacer: PacerHandle,
        transport: SwitchableTransportHandle,
        engine: RenderEngineHandle,
        target_ip_hint: Option<IpAddr>,
        lifx_port: u16,
    ) -> Self {
        Self {
            runtime,
            pacer,
            transport,
            engine,
            state: Arc::new(Mutex::new(DeviceControllerState {
                status: ConnectionState::Disconnected,
                discovered: Vec::new(),
                target_ip_hint,
                lifx_port,
            })),
        }
    }

    /// Returns the latest [`DeviceControllerState`] snapshot.
    #[must_use]
    pub fn snapshot(&self) -> DeviceControllerState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Starts an asynchronous LAN discovery scan and auto-connects the primary device if found.
    pub fn start_discovery(&self, target_ip: Option<IpAddr>) {
        let lifx_port = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.status = ConnectionState::Searching;
            if target_ip.is_some() {
                guard.target_ip_hint = target_ip;
            }
            guard.lifx_port
        };

        let controller = self.clone();
        self.runtime.spawn(async move {
            let cfg = DiscoveryConfig {
                lifx_port,
                target_ip,
                timeout: Duration::from_millis(2000),
                ..DiscoveryConfig::default()
            };

            match discover_devices(&cfg).await {
                Ok(devices) => {
                    let primary = select_primary_device(&devices).cloned();
                    {
                        let mut guard = controller
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        guard.discovered = devices;
                    }
                    if let Some(dev) = primary {
                        controller.attach_device(dev).await;
                    } else {
                        let mut guard = controller
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        guard.status = ConnectionState::Disconnected;
                    }
                }
                Err(err) => {
                    let mut guard = controller
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.status = ConnectionState::Error(err.to_string());
                }
            }
        });
    }

    /// Connects directly to a specific [`DiscoveredDevice`] from the list.
    pub fn select_device(&self, device: DiscoveredDevice) {
        let controller = self.clone();
        self.runtime.spawn(async move {
            controller.attach_device(device).await;
        });
    }

    /// Probes a user-entered IP address and connects if found.
    pub fn connect_ip(&self, ip: IpAddr) {
        self.start_discovery(Some(ip));
    }

    /// Detaches any active LIFX UDP socket, returning to offline preview mode.
    pub fn disconnect(&self) {
        self.transport.detach();
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.status = ConnectionState::Disconnected;
    }

    async fn attach_device(&self, device: DiscoveredDevice) {
        match self
            .transport
            .connect_device(&self.pacer, &device, DEFAULT_SOURCE_ID)
            .await
        {
            Ok(()) => {
                self.engine.trigger_immediate_override_render();
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.status = ConnectionState::Connected(device);
            }
            Err(err) => {
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.status = ConnectionState::Error(err.to_string());
            }
        }
    }
}
