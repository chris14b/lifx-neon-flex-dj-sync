use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use lights::audio::{AudioAnalyzerConfig, AudioCaptureService};
use lights::clock::{
    AbletonLinkClock, ClockManager, ClockManagerConfig, InternalClock, InternalClockConfig,
    LinkClockConfig, SharedClock,
};
use lights::config::{AppConfig, PhraseCategory};
use lights::engine::{
    AUDIO_BAND_SPLIT_SCENE_ID, BASIC_WARM_WHITE_SCENE_ID, BandSplitScene, BlankScene, Compositor,
    DEFAULT_BAND_SPLIT_HUES_DEG, FnEffect, MUSIC_MANUAL_SCENE_ID, OverrideSlot,
    PASSTHROUGH_SCENE_ID, RenderEngine, RenderEngineConfig, TRANSITION_SCENE_ID, TransitionScene,
    WarmGlowScene,
};
use lights::input::{
    ActionRouter, MidiInputService, OscReceiver, OscReceiverConfig, install_default_midimap,
};
use lights::lifx::{
    DEFAULT_SOURCE_ID, DiscoveryConfig, FrameHeader, FramePacer, HEADER_LEN, LifxPayload,
    LifxTarget, MacAddress, PKT_GET_EXTENDED_COLOR_ZONES, PacerConfig,
    SET_EXTENDED_COLOR_ZONES_PACKET_LEN, SwitchableUdpTransport, discover_devices, encode_packet,
    encode_zone_frame_into, select_primary_device,
};
use lights::ui::{
    DeviceController, LightsApp, PhraseReleaseController, default_trigger_pads,
    install_default_keymap,
};
use lights::{ClockSourceKind, Hsbk, LightsError, Result, ShowState, ZONE_COUNT, ZoneFrame};

fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = AppConfig::load_or_default(Path::new("lights.toml"))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match args.first().map(String::as_str) {
        Some("discover") => runtime.block_on(run_discover(&args[1..], &config)),
        Some("set-color") => runtime.block_on(run_set_color(&args[1..], &config)),
        Some("ui") | None => run_ui(&runtime, &config),
        Some("-h" | "--help" | "help") => {
            print_usage();
            Ok(())
        }
        Some(other) => Err(LightsError::InvalidInput(format!(
            "unknown subcommand `{other}` (run with `--help` for usage)"
        ))),
    }
}

fn run_ui(runtime: &tokio::runtime::Runtime, config: &AppConfig) -> Result<()> {
    let target_ip: Option<IpAddr> = config
        .device_ip
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|err| LightsError::Config(format!("invalid configured device_ip: {err}")))?;

    let (transport, transport_handle) = SwitchableUdpTransport::new();
    let pacer = {
        let _guard = runtime.enter();
        FramePacer::spawn_with_transport(
            transport,
            LifxTarget::new(DEFAULT_SOURCE_ID, MacAddress::BROADCAST),
            PacerConfig::with_max_fps(config.max_fps.max(1)),
        )?
    };
    let pacer_handle = pacer.handle();

    let mut clock_manager = ClockManager::with_config(
        ClockManagerConfig {
            active_source: config.clock_source,
            bumpless_internal_handoff: true,
            ..ClockManagerConfig::default()
        },
        InternalClock::new(InternalClockConfig::default()),
    );

    match runtime.block_on(AbletonLinkClock::connect(LinkClockConfig::default())) {
        Ok(link_clock) => {
            let select = config.clock_source == ClockSourceKind::AbletonLink;
            clock_manager.register_source(Box::new(link_clock), select);
        }
        Err(err) => {
            warn!(error = %err, "Ableton Link unavailable; falling back to internal clock");
        }
    }

    let shared_clock = SharedClock::new(clock_manager);

    let transition_scene = TransitionScene::new(TRANSITION_SCENE_ID);
    let transition_handle = transition_scene.state_handle();

    let mut compositor = Compositor::new();
    compositor.register_scene(Box::new(WarmGlowScene::new(BASIC_WARM_WHITE_SCENE_ID)));
    compositor.register_scene(Box::new(BlankScene::new(PASSTHROUGH_SCENE_ID)));
    compositor.register_scene(Box::new(transition_scene));
    compositor.register_scene(Box::new(BandSplitScene::new(
        AUDIO_BAND_SPLIT_SCENE_ID,
        DEFAULT_BAND_SPLIT_HUES_DEG.to_vec(),
    )));
    compositor.register_scene(Box::new(
        BandSplitScene::new(MUSIC_MANUAL_SCENE_ID, DEFAULT_BAND_SPLIT_HUES_DEG.to_vec())
            .with_ignore_phrases(true),
    ));
    compositor.register_override(OverrideSlot::new(
        100,
        Box::new(FnEffect::new("white_flash", |_ctx, zones| {
            *zones = [Hsbk::new(0, 0, u16::MAX, 6500); ZONE_COUNT];
        })),
    ));

    let initial_state = ShowState {
        active_scene_id: Some(PASSTHROUGH_SCENE_ID.to_owned()),
        ..ShowState::default()
    };

    let engine = {
        let _guard = runtime.enter();
        RenderEngine::spawn(
            RenderEngineConfig::default(),
            compositor,
            initial_state,
            shared_clock.clone(),
            pacer_handle.clone(),
        )?
    };
    {
        let handle = engine.handle();
        handle.set_transition_handle(transition_handle.clone());
        handle.set_transport_handle(transport_handle.clone());
    }

    let router = ActionRouter::new(shared_clock, engine.handle());
    install_default_keymap(&router);
    install_default_midimap(&router);

    let midi_service = match MidiInputService::spawn(router.clone(), config.midi_port.clone()) {
        Ok(svc) => Some(svc),
        Err(err) => {
            warn!(error = %err, "Failed to initialize CoreMIDI input service");
            None
        }
    };
    let midi_handle = midi_service.as_ref().map(MidiInputService::handle);

    let osc_receiver = {
        let _guard = runtime.enter();
        match OscReceiver::spawn(
            OscReceiverConfig {
                port: config.osc_port,
                forward_master_beat_triggers: config.osc_forward_beat_triggers,
                ..OscReceiverConfig::default()
            },
            router.clone(),
        ) {
            Ok(rx) => {
                info!(addr = %rx.local_addr(), "Listening for rkbx_link OSC packets");
                Some(rx)
            }
            Err(err) => {
                warn!(port = config.osc_port, error = %err, "Failed to bind rkbx_link OSC UDP port");
                None
            }
        }
    };
    let osc_handle = osc_receiver.as_ref().map(OscReceiver::handle);

    let audio_service = match AudioCaptureService::spawn(
        AudioAnalyzerConfig::default(),
        engine.handle(),
    ) {
        Ok(svc) => Some(svc),
        Err(err) => {
            warn!(error = %err, "Failed to initialize CoreAudio analyzer service");
            None
        }
    };
    let audio_handle = audio_service.as_ref().map(AudioCaptureService::handle);

    let phrase_ctrl = PhraseReleaseController::with_brightness(
        config.phrase_release.clone(),
        config.phrase_brightness.clone(),
    );
    phrase_ctrl.sync_brightness_to_engine(None, &engine.handle());
    if let Some(audio_for_phrase) = audio_handle.clone() {
        phrase_ctrl.sync_to_audio(None, &audio_for_phrase);
    }
    {
        let mut state_rx = engine.handle().subscribe_state();
        let phrase_ctrl_bg = phrase_ctrl.clone();
        let engine_for_phrase = engine.handle();
        let audio_for_phrase = audio_handle.clone();
        runtime.spawn(async move {
            let mut last_label = state_rx.borrow().phrase.label.clone();
            let mut last_cat = PhraseCategory::from_label(last_label.as_deref());
            while state_rx.changed().await.is_ok() {
                let current_label = state_rx.borrow_and_update().phrase.label.clone();
                if current_label != last_label {
                    let current_cat = PhraseCategory::from_label(current_label.as_deref());
                    if last_cat == PhraseCategory::Up && current_cat == PhraseCategory::Chorus {
                        info!(
                            from = ?last_label,
                            to = ?current_label,
                            "Phrase transition Up -> Chorus: rotating scene hues +120°"
                        );
                        engine_for_phrase.rotate_scene_hues(120.0);
                    }
                    phrase_ctrl_bg
                        .sync_brightness_to_engine(current_label.as_deref(), &engine_for_phrase);
                    if let Some(audio) = &audio_for_phrase {
                        phrase_ctrl_bg.sync_to_audio(current_label.as_deref(), audio);
                    }
                    last_label = current_label;
                    last_cat = current_cat;
                }
            }
        });
    }

    let device_controller = DeviceController::new(
        runtime.handle().clone(),
        pacer_handle.clone(),
        transport_handle,
        engine.handle(),
        target_ip,
        config.lifx_port,
    );
    device_controller.start_discovery(target_ip);

    info!(
        zones = ZONE_COUNT,
        lifx_port = config.lifx_port,
        max_fps = config.max_fps,
        clock_source = ?config.clock_source,
        osc_port = config.osc_port,
        "Launching LIFX Neon Flex DJ Sync UI"
    );

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 740.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    let initial_config = config.clone();
    let ui_result = eframe::run_native(
        "LIFX Neon Flex DJ Sync",
        native_options,
        Box::new(move |_cc| {
            let mut app = LightsApp::new(
                router,
                pacer_handle,
                device_controller,
                default_trigger_pads(),
            )
            .with_transition_handle(transition_handle)
            .with_config(initial_config, "lights.toml")
            .with_phrase_controller(phrase_ctrl);
            if let Some(osc_handle) = osc_handle {
                app = app.with_osc_handle(osc_handle);
            }
            if let Some(audio_handle) = audio_handle {
                app = app.with_audio_handle(audio_handle);
            }
            if let Some(midi_handle) = midi_handle {
                app = app.with_midi_handle(midi_handle);
            }
            Ok(Box::new(app))
        }),
    );

    if let Some(midi) = midi_service {
        midi.shutdown();
    }
    if let Some(audio) = audio_service {
        let _ = audio.shutdown();
    }

    runtime.block_on(async {
        if let Some(osc) = osc_receiver {
            let _ = osc.shutdown().await;
        }
        let _ = engine.shutdown().await;
        let _ = pacer.shutdown().await;
    });

    ui_result.map_err(|err| LightsError::Io(std::io::Error::other(format!("UI error: {err}"))))
}

async fn run_discover(args: &[String], config: &AppConfig) -> Result<()> {
    let mut target_ip: Option<IpAddr> = config
        .device_ip
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|err| LightsError::Config(format!("invalid configured device_ip: {err}")))?;
    let mut timeout_ms: u64 = 3000;
    let mut lifx_port: u16 = config.lifx_port;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--ip" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    LightsError::InvalidInput("missing IP address after `--ip`".to_owned())
                })?;
                target_ip = Some(raw.parse::<IpAddr>().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid IP address `{raw}`: {err}"))
                })?);
                idx += 2;
            }
            "--timeout-ms" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    LightsError::InvalidInput(
                        "missing millisecond duration after `--timeout-ms`".to_owned(),
                    )
                })?;
                timeout_ms = raw.parse::<u64>().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--timeout-ms` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "--port" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    LightsError::InvalidInput("missing port number after `--port`".to_owned())
                })?;
                lifx_port = raw.parse::<u16>().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--port` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            unknown => {
                return Err(LightsError::InvalidInput(format!(
                    "unknown flag `{unknown}` for `discover`"
                )));
            }
        }
    }

    let discovery_cfg = DiscoveryConfig {
        lifx_port,
        target_ip,
        timeout: Duration::from_millis(timeout_ms),
        ..DiscoveryConfig::default()
    };

    println!(
        "Scanning LAN for LIFX devices (port {}, timeout {} ms{})...",
        discovery_cfg.lifx_port,
        timeout_ms,
        discovery_cfg
            .target_ip
            .map(|ip| format!(", target {ip}"))
            .unwrap_or_default()
    );

    let devices = discover_devices(&discovery_cfg).await?;
    if devices.is_empty() {
        println!("No LIFX devices responded.");
        println!("Tips: verify the Neon Flex is powered on and on the same Wi-Fi subnet, or pass `--ip <DEVICE_IP>`.");
        return Ok(());
    }

    let primary_mac = select_primary_device(&devices).map(|d| d.mac);
    println!("Found {} LIFX device(s):", devices.len());
    for dev in &devices {
        let marker = if Some(dev.mac) == primary_mac {
            " [selected]"
        } else {
            ""
        };
        let label = dev.label.as_deref().unwrap_or("<unknown>");
        let zones = dev
            .zones_count
            .map(|z| format!("{z} zones"))
            .unwrap_or_else(|| "single-zone / unknown".to_owned());
        let power = match dev.power_level {
            Some(0) => "off".to_owned(),
            Some(65535) => "on".to_owned(),
            Some(lvl) => format!("level {lvl}"),
            None => "unknown".to_owned(),
        };
        println!(
            "  - {label}{marker}\n    MAC:     {}\n    IP:      {}:{}\n    Product: vendor={:?} product={:?} hw_ver={:?}\n    Zones:   {} (extended_zones={})\n    Power:   {}",
            dev.mac,
            dev.ip,
            dev.port,
            dev.vendor,
            dev.product,
            dev.hardware_version,
            zones,
            dev.supports_extended_zones,
            power,
        );
    }

    Ok(())
}

async fn run_set_color(args: &[String], config: &AppConfig) -> Result<()> {
    let mut target_ip: Option<IpAddr> = config
        .device_ip
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|err| LightsError::Config(format!("invalid configured device_ip: {err}")))?;
    let mut timeout_ms: u64 = 3000;
    let mut lifx_port: u16 = config.lifx_port;
    let mut hue: Option<f32> = None;
    let mut saturation: Option<f32> = None;
    let mut brightness: Option<f32> = None;
    let mut kelvin: u16 = Hsbk::DEFAULT_KELVIN;
    let mut duration_ms: u32 = 0;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--ip" => {
                let raw = next_arg(args, idx, "--ip")?;
                target_ip = Some(raw.parse::<IpAddr>().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid IP address `{raw}`: {err}"))
                })?);
                idx += 2;
            }
            "--timeout-ms" => {
                let raw = next_arg(args, idx, "--timeout-ms")?;
                timeout_ms = raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--timeout-ms` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "--port" => {
                let raw = next_arg(args, idx, "--port")?;
                lifx_port = raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--port` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "--hue" => {
                let raw = next_arg(args, idx, "--hue")?;
                hue = Some(raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--hue` `{raw}`: {err}"))
                })?);
                idx += 2;
            }
            "--saturation" => {
                let raw = next_arg(args, idx, "--saturation")?;
                saturation = Some(raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--saturation` `{raw}`: {err}"))
                })?);
                idx += 2;
            }
            "--brightness" => {
                let raw = next_arg(args, idx, "--brightness")?;
                brightness = Some(raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--brightness` `{raw}`: {err}"))
                })?);
                idx += 2;
            }
            "--kelvin" => {
                let raw = next_arg(args, idx, "--kelvin")?;
                kelvin = raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--kelvin` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "--duration-ms" => {
                let raw = next_arg(args, idx, "--duration-ms")?;
                duration_ms = raw.parse().map_err(|err| {
                    LightsError::InvalidInput(format!("invalid `--duration-ms` `{raw}`: {err}"))
                })?;
                idx += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            unknown => {
                return Err(LightsError::InvalidInput(format!(
                    "unknown flag `{unknown}` for `set-color`"
                )));
            }
        }
    }

    let hue = hue.ok_or_else(|| {
        LightsError::InvalidInput("missing required `--hue <DEG>` argument".to_owned())
    })?;
    let saturation = saturation.ok_or_else(|| {
        LightsError::InvalidInput("missing required `--saturation <0..1>` argument".to_owned())
    })?;
    let brightness = brightness.ok_or_else(|| {
        LightsError::InvalidInput("missing required `--brightness <0..1>` argument".to_owned())
    })?;

    let discovery_cfg = DiscoveryConfig {
        lifx_port,
        target_ip,
        timeout: Duration::from_millis(timeout_ms),
        ..DiscoveryConfig::default()
    };
    let devices = discover_devices(&discovery_cfg).await?;
    let device = select_primary_device(&devices).ok_or_else(|| {
        LightsError::InvalidInput("no LIFX devices found on the LAN".to_owned())
    })?;

    let color = Hsbk::from_normalized(hue, saturation, brightness, kelvin);
    let frame = ZoneFrame::filled(color);
    let mut pkt_buf = [0u8; SET_EXTENDED_COLOR_ZONES_PACKET_LEN];
    let len = encode_zone_frame_into(
        &mut pkt_buf,
        LifxTarget::new(DEFAULT_SOURCE_ID, device.mac),
        1,
        duration_ms,
        &frame,
    )?;

    let socket =
        UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    socket.send_to(&pkt_buf[..len], device.socket_addr()).await?;

    // Wait briefly if a transition duration was requested, then verify zone state via GetExtendedColorZones.
    if duration_ms > 0 {
        sleep(Duration::from_millis(u64::from(duration_ms).min(1000))).await;
    } else {
        sleep(Duration::from_millis(50)).await;
    }

    let mut query_buf = [0u8; HEADER_LEN];
    let query_hdr = FrameHeader::query(
        DEFAULT_SOURCE_ID,
        device.mac,
        false,
        2,
        PKT_GET_EXTENDED_COLOR_ZONES,
    );
    let query_len = encode_packet(query_hdr, &LifxPayload::GetExtendedColorZones, &mut query_buf)?;
    socket
        .send_to(&query_buf[..query_len], device.socket_addr())
        .await?;

    let mut recv_buf = [0u8; 1024];
    let deadline = Instant::now() + Duration::from_millis(1000);
    let mut confirmed = None;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            _ = sleep(remaining) => break,
            recv = socket.recv_from(&mut recv_buf) => {
                if let Ok((n, _)) = recv
                    && let Ok((hdr, LifxPayload::StateExtendedColorZones(state))) =
                        lights::lifx::decode_packet(&recv_buf[..n])
                    && hdr.target == device.mac
                {
                    confirmed = Some(state);
                    break;
                }
            }
        }
    }

    let label = device.label.as_deref().unwrap_or("<unknown>");
    println!(
        "Sent SetExtendedColorZones ({len} bytes) to {label} ({} @ {}) -> {:?}",
        device.mac,
        device.socket_addr(),
        color
    );
    if let Some(state) = confirmed {
        println!(
            "Device confirmed StateExtendedColorZones: zones_count={}, zone[0]={:?}, zone[59]={:?}",
            state.zones_count, state.colors[0], state.colors[59]
        );
    } else {
        println!("Packet sent; did not receive StateExtendedColorZones confirmation within 1000 ms.");
    }

    Ok(())
}

fn next_arg<'a>(args: &'a [String], idx: usize, flag: &str) -> Result<&'a str> {
    args.get(idx + 1).map(String::as_str).ok_or_else(|| {
        LightsError::InvalidInput(format!("missing value after `{flag}`"))
    })
}

fn print_usage() {
    println!(
        "Usage:\n  lights [ui]                     Launch live-performance control UI (default)\n  lights discover [OPTIONS]       Discover LIFX devices on the LAN\n  lights set-color [OPTIONS]      Send a uniform HSBK frame to all 60 zones\n\nDiscover options:\n  --ip <IP>                       Unicast probe a specific device IP alongside broadcast\n  --timeout-ms <MS>               Discovery listen window in milliseconds (default: 3000)\n  --port <PORT>                   LIFX UDP port (default: 56700)\n\nSet-color options:\n  --hue <DEG>                     Hue in degrees [0, 360)\n  --saturation <0..1>             Normalized saturation [0.0, 1.0]\n  --brightness <0..1>             Normalized brightness [0.0, 1.0]\n  --kelvin <K>                    Color temperature in Kelvin (default: 3500)\n  --duration-ms <MS>              Transition duration in milliseconds (default: 0)\n  --ip <IP>                       Target device IP (auto-discovers if omitted)"
    );
}
