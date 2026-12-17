use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lights::clock::{ClockManager, ClockSource, InternalClock, InternalClockConfig, SharedClock};
use lights::engine::{
    Compositor, FnEffect, OverrideSlot, RenderEngine, RenderEngineConfig, SolidTestScene,
};
use lights::input::{
    ActionRouter, ContinuousTarget, HookTrigger, KeyBinding, KeyChord, KeyCode, KeyEvent, KeyMap,
    KeyModifiers,
};
use lights::lifx::{
    DEFAULT_SOURCE_ID, FramePacer, LifxPayload, LifxTarget, MacAddress, PacerConfig,
    PacketTransport, decode_packet,
};
use lights::{Action, ClockSnapshot, ClockSourceKind, ClockState, Hsbk, ShowState, ZONE_COUNT};

#[derive(Debug, Clone)]
struct RecordedPacket {
    sent_at: tokio::time::Instant,
    bytes: Vec<u8>,
}

#[derive(Debug, Default, Clone)]
struct MockTransport {
    sent: Arc<Mutex<Vec<RecordedPacket>>>,
}

impl MockTransport {
    fn new() -> (Self, Arc<Mutex<Vec<RecordedPacket>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                sent: Arc::clone(&sent),
            },
            sent,
        )
    }
}

impl PacketTransport for MockTransport {
    async fn send_packet<'a>(&'a mut self, packet: &'a [u8]) -> lights::Result<usize> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedPacket {
                sent_at: tokio::time::Instant::now(),
                bytes: packet.to_vec(),
            });
        Ok(packet.len())
    }
}

struct MockAudioClock {
    bpm: f64,
    anchor: std::time::Instant,
}

impl ClockSource for MockAudioClock {
    fn kind(&self) -> ClockSourceKind {
        ClockSourceKind::Audio
    }

    fn snapshot(&self, now: std::time::Instant) -> ClockSnapshot {
        let beat = now.duration_since(self.anchor).as_secs_f64() * (self.bpm / 60.0);
        ClockState::from_beat(ClockSourceKind::Audio, self.bpm, beat, 4.0, true, 0, now)
    }
}

fn test_target() -> LifxTarget {
    LifxTarget::new(
        DEFAULT_SOURCE_ID,
        MacAddress([0xd0, 0x73, 0xd5, 0x11, 0x22, 0x33]),
    )
}

fn latest_zone_cmd(
    sent: &Arc<Mutex<Vec<RecordedPacket>>>,
) -> (tokio::time::Instant, lights::lifx::SetExtendedColorZones) {
    let guard = sent.lock().unwrap_or_else(PoisonError::into_inner);
    let last = guard.last().expect("at least one packet dispatched");
    let (_, payload) = decode_packet(&last.bytes).expect("decode lifx packet");
    match payload {
        LifxPayload::SetExtendedColorZones(cmd) => (last.sent_at, cmd),
        other => panic!("unexpected LIFX payload: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn key_down_up_and_programmatic_actions_update_show_state_and_dispatch_immediately() {
    let (transport, sent) = MockTransport::new();
    let pacer = FramePacer::spawn_with_transport(
        transport,
        test_target(),
        PacerConfig {
            max_fps: 5, // 200ms normal cadence so priority preemption is unmistakable
            min_guard_interval: Duration::from_millis(8),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        },
    )
    .expect("spawn pacer");

    let start_std = tokio::time::Instant::now().into_std();
    let mut clock_mgr = ClockManager::new(InternalClock::with_start_time(
        InternalClockConfig {
            initial_bpm: 120.0,
            quantum: 4.0,
            start_playing: true,
            ..InternalClockConfig::default()
        },
        start_std,
    ));
    clock_mgr.register_source(
        Box::new(MockAudioClock {
            bpm: 136.0,
            anchor: start_std,
        }),
        false,
    );
    let clock = SharedClock::new(clock_mgr);

    let mut compositor = Compositor::new();
    compositor.register_scene(Box::new(SolidTestScene::new(
        "scene_a",
        Hsbk::new(5000, 65535, 30000, 3500),
    )));
    compositor.register_scene(Box::new(SolidTestScene::new(
        "scene_b",
        Hsbk::new(20000, 65535, 50000, 4000),
    )));
    compositor.register_override(OverrideSlot::new(
        100,
        Box::new(FnEffect::new("strobe", |_ctx, zones| {
            *zones = [Hsbk::new(0, 0, 65535, 6500); ZONE_COUNT];
        })),
    ));

    let engine = RenderEngine::spawn(
        RenderEngineConfig { tick_rate_hz: 60 },
        compositor,
        ShowState {
            active_scene_id: Some("scene_a".to_owned()),
            master_brightness: 1.0,
            ..ShowState::default()
        },
        clock.clone(),
        pacer.handle(),
    )
    .expect("spawn engine");
    let engine_handle = engine.handle();

    let mut keymap = KeyMap::new();
    keymap.bind(
        KeyCode::Num2,
        KeyBinding::trigger(Action::ActivateScene("scene_b".to_owned())),
    );
    keymap.bind(KeyCode::Space, KeyBinding::momentary_override("strobe"));
    keymap.bind(
        KeyChord::with_modifiers(KeyCode::B, KeyModifiers::NONE),
        KeyBinding::trigger(Action::ToggleBlackout),
    );
    keymap.bind(KeyCode::T, KeyBinding::trigger(Action::TapTempo));

    let router = ActionRouter::with_keymap(clock.clone(), engine_handle.clone(), keymap);
    router.bind_hook(
        HookTrigger::PhraseLabel("Drop".to_owned()),
        Action::ActivateScene("scene_b".to_owned()),
    );

    let t0 = tokio::time::Instant::now();
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 1);

    // 1. Key-down Space (momentary strobe) at t = 15ms (< 200ms cadence, > 8ms guard).
    tokio::time::advance(Duration::from_millis(15)).await;
    let down_outcomes = router
        .handle_key_event(KeyEvent::down(KeyCode::Space))
        .expect("key down space");
    assert_eq!(down_outcomes.len(), 1);
    assert!(down_outcomes[0].immediate_dispatch);
    assert!(engine_handle.state().active_overrides.contains("strobe"));

    // Repeated key-down while held must NOT emit duplicate actions.
    let repeat_outcomes = router
        .handle_key_event(KeyEvent::repeat_chord(KeyChord::new(KeyCode::Space)))
        .expect("repeat space");
    assert!(repeat_outcomes.is_empty());

    tokio::task::yield_now().await;
    let count_after_strobe = sent.lock().expect("lock").len();
    assert_eq!(count_after_strobe, 2);
    let (sent_at, cmd) = latest_zone_cmd(&sent);
    assert_eq!(sent_at.duration_since(t0), Duration::from_millis(15));
    assert_eq!(cmd.colors[0].brightness, 65535);
    assert_eq!(cmd.colors[0].kelvin, 6500);

    // 2. Key-up Space at t = 30ms -> immediate release back to scene_a.
    tokio::time::advance(Duration::from_millis(15)).await;
    let up_outcomes = router
        .handle_key_event(KeyEvent::up(KeyCode::Space))
        .expect("key up space");
    assert_eq!(up_outcomes.len(), 1);
    assert!(!engine_handle.state().active_overrides.contains("strobe"));

    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 3);
    let (sent_at, cmd) = latest_zone_cmd(&sent);
    assert_eq!(sent_at.duration_since(t0), Duration::from_millis(30));
    assert_eq!(cmd.colors[0].hue, 5000);
    assert_eq!(cmd.colors[0].brightness, 30000);

    // 3. Key-down Num2 -> switches to scene_b immediately at t = 45ms.
    tokio::time::advance(Duration::from_millis(15)).await;
    router
        .handle_key_event(KeyEvent::down(KeyCode::Num2))
        .expect("key down num2");
    assert_eq!(
        engine_handle.state().active_scene_id.as_deref(),
        Some("scene_b")
    );
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 4);
    let (sent_at, cmd) = latest_zone_cmd(&sent);
    assert_eq!(sent_at.duration_since(t0), Duration::from_millis(45));
    assert_eq!(cmd.colors[0].hue, 20000);
    assert_eq!(cmd.colors[0].brightness, 50000);

    // 4. Continuous master dimmer action at t = 60ms -> scales scene_b to 50% immediately.
    tokio::time::advance(Duration::from_millis(15)).await;
    router
        .dispatch_continuous(&ContinuousTarget::default(), 0.5)
        .expect("dimmer 50%");
    assert!((engine_handle.state().master_brightness - 0.5).abs() < f32::EPSILON);
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 5);
    let (sent_at, cmd) = latest_zone_cmd(&sent);
    assert_eq!(sent_at.duration_since(t0), Duration::from_millis(60));
    assert_eq!(cmd.colors[0].brightness, 25000);

    // 5. Key-down B toggles blackout on at t = 75ms -> immediate 0 brightness frame.
    tokio::time::advance(Duration::from_millis(15)).await;
    router
        .handle_key_event(KeyEvent::down(KeyCode::B))
        .expect("toggle blackout");
    assert!(engine_handle.state().blackout);
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 6);
    let (_, cmd) = latest_zone_cmd(&sent);
    assert!(cmd.colors.iter().all(|c| c.brightness == 0));

    // Programmatic Blackout(false) restores scene_b at 50% at t = 90ms.
    tokio::time::advance(Duration::from_millis(15)).await;
    router
        .dispatch(Action::SetBlackout(false))
        .expect("clear blackout");
    assert!(!engine_handle.state().blackout);
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().expect("lock").len(), 7);
    let (_, cmd) = latest_zone_cmd(&sent);
    assert_eq!(cmd.colors[0].brightness, 25000);

    // 6. Tap tempo via keyboard (two taps 400ms apart -> 150 BPM) & phase nudge.
    tokio::time::advance(Duration::from_millis(20)).await;
    router
        .handle_key_event(KeyEvent::down(KeyCode::T))
        .expect("tap 1");
    router
        .handle_key_event(KeyEvent::up(KeyCode::T))
        .expect("tap 1 up");

    tokio::time::advance(Duration::from_millis(400)).await;
    router
        .handle_key_event(KeyEvent::down(KeyCode::T))
        .expect("tap 2");
    router
        .handle_key_event(KeyEvent::up(KeyCode::T))
        .expect("tap 2 up");
    assert!((engine_handle.state().clock.bpm - 150.0).abs() < 1e-6);

    router
        .dispatch(Action::NudgePhase(0.25))
        .expect("nudge phase");
    assert!((engine_handle.state().clock.beat_phase - 0.25).abs() < 1e-6);

    // 7. SetClockSource switches active source to Audio (136 BPM) and syncs ShowState.
    router
        .dispatch(Action::SetClockSource(ClockSourceKind::Audio))
        .expect("switch to audio clock");
    assert_eq!(engine_handle.state().clock.source, ClockSourceKind::Audio);
    assert_eq!(engine_handle.state().clock.bpm, 136.0);

    // 8. Phrase hook fires ActivateScene("scene_b") after switching back to scene_a.
    tokio::time::advance(Duration::from_millis(20)).await;
    router
        .dispatch(Action::ActivateScene("scene_a".to_owned()))
        .expect("activate scene_a");
    tokio::task::yield_now().await;
    assert_eq!(
        engine_handle.state().active_scene_id.as_deref(),
        Some("scene_a")
    );

    tokio::time::advance(Duration::from_millis(20)).await;
    let hook_outcomes = router
        .trigger_hook(&HookTrigger::PhraseLabel("Drop".to_owned()))
        .expect("trigger phrase hook");
    assert_eq!(hook_outcomes.len(), 1);
    assert_eq!(
        engine_handle.state().active_scene_id.as_deref(),
        Some("scene_b")
    );

    // 9. Focus loss releases any held momentary override.
    tokio::time::advance(Duration::from_millis(20)).await;
    router
        .handle_key_event(KeyEvent::down(KeyCode::Space))
        .expect("hold space");
    assert!(engine_handle.state().active_overrides.contains("strobe"));

    tokio::time::advance(Duration::from_millis(20)).await;
    let released = router.release_held_keys().expect("release held keys");
    assert_eq!(released.len(), 1);
    assert!(!engine_handle.state().active_overrides.contains("strobe"));

    let stats = router.telemetry();
    assert!(stats.dispatched_actions >= 12);
    assert!(stats.priority_actions >= 8);
    assert!(stats.key_events_processed >= 10);
    assert_eq!(stats.failed_actions, 0);

    engine.shutdown().await.expect("shutdown engine");
    pacer.shutdown().await.expect("shutdown pacer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_router_dispatches_safely_from_non_tokio_os_thread() {
    let (transport, sent) = MockTransport::new();
    let pacer = FramePacer::spawn_with_transport(
        transport,
        test_target(),
        PacerConfig {
            max_fps: 5,
            min_guard_interval: Duration::from_millis(5),
            deduplicate_frames: true,
            fps_window: Duration::from_secs(1),
            default_duration_ms: 0,
        },
    )
    .expect("spawn pacer");

    let clock = SharedClock::new(ClockManager::new(InternalClock::default()));
    let mut compositor = Compositor::new();
    compositor.register_scene(Box::new(SolidTestScene::new(
        "base",
        Hsbk::new(1000, 65535, 30000, 3500),
    )));
    compositor.register_override(OverrideSlot::new(
        50,
        Box::new(FnEffect::new("flash", |_ctx, zones| {
            *zones = [Hsbk::new(0, 0, 65535, 6500); ZONE_COUNT];
        })),
    ));

    let engine = RenderEngine::spawn(
        RenderEngineConfig { tick_rate_hz: 60 },
        compositor,
        ShowState {
            active_scene_id: Some("base".to_owned()),
            master_brightness: 1.0,
            ..ShowState::default()
        },
        clock.clone(),
        pacer.handle(),
    )
    .expect("spawn engine");

    let router = ActionRouter::new(clock, engine.handle());
    router.bind_key(KeyCode::Space, KeyBinding::momentary_override("flash"));

    tokio::time::sleep(Duration::from_millis(20)).await;
    let baseline = sent.lock().expect("lock").len();

    // Invoke router from a plain std::thread (like eframe UI or midir callback thread).
    let thread_router = router.clone();
    std::thread::spawn(move || {
        thread_router
            .handle_key_event(KeyEvent::down(KeyCode::Space))
            .expect("key down from OS thread");
    })
    .join()
    .expect("join OS thread");

    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(router.engine().state().active_overrides.contains("flash"));
    assert!(sent.lock().expect("lock").len() > baseline);

    let (_, cmd) = latest_zone_cmd(&sent);
    assert_eq!(cmd.colors[0].brightness, 65535);

    engine.shutdown().await.expect("shutdown engine");
    pacer.shutdown().await.expect("shutdown pacer");
}
