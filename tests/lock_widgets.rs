use hearth::{
    interactive::InteractiveScene,
    lock_widgets::{
        self, Click, Config, Data, Notes, Show, Theme, Update, apply, choose_player, click,
        media_request, parse_cpu, parse_memory, parse_notifications, scene, weather_icon,
    },
    mpris::{Capabilities, Metadata, PlaybackStatus, Player},
    session_lock::{Backdrop, Face, LockModel, core_layout},
    weather::{Current, Today, WeatherState},
};
use serde_json::{Value, json};

const HISTORY: &str = r#"{"version":1,"next_id":9,"dnd":false,"records":[
  {"app_name":"Chat","summary":"Private subject","body":"<b>secret &amp; body</b>","closed_reason":null,"transient":false},
  {"app_name":"Chat","summary":"Expired subject","body":"old","closed_reason":1,"transient":false},
  {"app_name":"Mail","summary":"Dismissed subject","body":"gone","closed_reason":2,"transient":false}
]}"#;

fn config(text: &str) -> Config {
    Config::parse(text).expect("config")
}

fn everything() -> Config {
    config(
        r#"{"left":["weather","media","bogus"],"right":["resources","notifications","fetch","resources"],
            "avatar":{"seal":true},"icon_font":"Icons","icons":{"play":"p","weather-clear":"w"},
            "style":{"frame":"primary","border":"accent","cards":{"media":{"radius":28,"frame":false}}},
            "session":[{"label":"Reboot","icon":"r","command":["true"]},{"label":"Off","command":["true"],"danger":true}]}"#,
    )
}

fn face() -> Face {
    Face {
        hours: "12".into(),
        minutes: "00".into(),
        date: "MONDAY".into(),
        letter_spacing: 6.0,
        ..Face::default()
    }
}

fn player(identity: &str, status: PlaybackStatus) -> Player {
    Player {
        name: format!("org.mpris.MediaPlayer2.{identity}"),
        owner: ":1.2".into(),
        identity: identity.into(),
        playback_status: status,
        metadata: Metadata {
            track_id: None,
            title: Some("Title".into()),
            artist: vec!["Artist".into()],
            album: None,
            length_us: None,
            art_url: None,
            url: None,
        },
        position_us: 0,
        volume: 1.0,
        rate: 1.0,
        shuffle: None,
        loop_status: None,
        capabilities: Capabilities {
            control: true,
            play: true,
            pause: true,
            next: true,
            previous: false,
            seek: false,
        },
    }
}

fn find<'a>(nodes: &'a [Value], key: &str) -> Option<&'a Value> {
    nodes.iter().find(|n| n["key"] == key)
}

#[test]
fn notification_text_is_hidden_unless_the_config_asks_for_it() {
    for show in [Show::Count, Show::Apps] {
        let notes = parse_notifications(HISTORY, show).expect("history");
        let held = format!("{notes:?}");
        assert_eq!(notes.count, 2, "dismissed notifications are not counted");
        assert!(
            !held.contains("subject") && !held.contains("secret"),
            "{held}"
        );
    }
    let summaries = format!(
        "{:?}",
        parse_notifications(HISTORY, Show::Summaries).expect("history")
    );
    assert!(summaries.contains("Private subject") && !summaries.contains("secret"));
    let bodies = parse_notifications(HISTORY, Show::Bodies).expect("history");
    assert_eq!(bodies.groups[0].lines[0], "Private subject secret & body");
}

#[test]
fn an_unconfigured_or_misspelt_level_stays_hidden() {
    assert_eq!(config("{}").notifications.show, Show::Count);
    assert!(Config::parse(r#"{"notifications":{"show":"all"}}"#).is_err());
}

#[test]
fn a_hidden_level_draws_no_notification_text() {
    let data = Data {
        notes: Some(parse_notifications(HISTORY, Show::Count).expect("history")),
        ..Data::default()
    };
    let nodes = scene(&everything(), &data, &Theme::default(), 1920.0, 1080.0);
    let drawn = serde_json::to_string(&nodes).expect("json");
    assert!(drawn.contains("2 notifications") && drawn.contains("Unlock for notifications"));
    assert!(!drawn.contains("subject"));
}

#[test]
fn a_broken_config_file_gives_no_widgets() {
    let root = std::env::temp_dir().join(format!("hearth-lock-widgets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    for text in ["{", r#"{"left":"media"}"#, "[]"] {
        std::fs::write(root.join("lock.json"), text).expect("write");
        let config = Config::load(Some(&root));
        assert!(
            config.left.is_empty() && config.fingerprint.is_none(),
            "{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_widget_scene_is_one_the_renderer_accepts() {
    let picture = |side: u32| Backdrop {
        width: side,
        height: side,
        rgba: vec![255; (side * side * 4) as usize],
    };
    let mut playing = player("Spotify", PlaybackStatus::Playing);
    playing.metadata.art_url = Some("file:///art".into());
    let mut data = Data {
        players: vec![playing],
        notes: Some(parse_notifications(HISTORY, Show::Bodies).expect("history")),
        weather: Some(WeatherState {
            location: None,
            unit: "C".into(),
            fetched_at_ms: 0,
            current: Current {
                temperature: -3.4,
                apparent: -5.0,
                code: 0,
                description: "Clear".into(),
                humidity: 50,
                wind_kmh: 4.0,
            },
            today: Today {
                max: 1.0,
                min: -6.0,
            },
            hours: Vec::new(),
        }),
        avatar: Some(picture(96)),
        art: Some(("file:///art".into(), picture(256))),
        ..Data::default()
    };
    assert_eq!(weather_icon(0), "weather-clear");
    for (width, height) in [(1920.0, 1080.0), (1280.0, 720.0), (800.0, 600.0)] {
        for filled in [false, true] {
            if !filled {
                data.notes = None;
            }
            let mut nodes = LockModel::new("s".into()).scene(width, height, &face());
            nodes.extend(scene(
                &everything(),
                &data,
                &Theme::default(),
                width,
                height,
            ));
            assert_eq!(find(&nodes, "w-media-art").is_some(), width == 1920.0);
            let mut renderer = InteractiveScene::new();
            renderer.apply(&nodes).expect("valid scene");
            renderer.scene().expect("drawable");
        }
    }
}

#[test]
fn a_refused_widget_leaves_the_password_field() {
    let core = LockModel::new("s".into()).scene(1920.0, 1080.0, &face());
    let broken = vec![json!({"key":"field","kind":"rect"})];
    let mut renderer = InteractiveScene::new();
    apply(&mut renderer, core, broken).expect("the core alone applies");
    let [x, y, w, h] = core_layout(1920.0, 1080.0).submit_area();
    assert_eq!(
        renderer.input_at(x + w / 2.0, y + h / 2.0).as_deref(),
        Some("submit")
    );
}

#[test]
fn side_widgets_keep_clear_of_the_centre() {
    let (width, height) = (1920.0, 1080.0);
    let data = Data {
        players: vec![player("Spotify", PlaybackStatus::Playing)],
        ..Data::default()
    };
    let nodes = scene(&everything(), &data, &Theme::default(), width, height);
    let core = core_layout(width, height);
    let mut renderer = InteractiveScene::new();
    renderer.apply(&nodes).expect("valid scene");
    let mut hits = std::collections::BTreeSet::new();
    for y in (0..1080).step_by(4) {
        for x in (0..1920).step_by(4) {
            let (x, y) = (x as f32, y as f32);
            let Some(key) = renderer.input_at(x, y) else {
                continue;
            };
            if key.starts_with("w-session-") {
                let [left, top, w, h] = core.session;
                assert!(
                    x >= left && x <= left + w && y >= top && y <= top + h,
                    "{key} at {x},{y}"
                );
            } else {
                assert!(x < core.field[0] && y > height / 2.0, "{key} at {x},{y}");
            }
            hits.insert(key);
        }
    }
    for key in ["w-session-0", "w-session-1", "w-media-play"] {
        assert!(hits.contains(key), "{key} cannot be clicked");
    }
    assert!(find(&nodes, "w-bogus").is_none());
    let narrow = scene(
        &everything(),
        &Data::default(),
        &Theme::default(),
        1000.0,
        800.0,
    );
    assert!(find(&narrow, "w-left").is_none() && find(&narrow, "w-session-0").is_some());
}

#[test]
fn buttons_map_to_actions_on_the_shown_player() {
    assert_eq!(click("w-session-1"), Some(Click::Session(1)));
    assert_eq!(click("w-session-1-content"), None);
    assert_eq!(click("submit"), Some(Click::Submit));
    let players = [
        player("mpv", PlaybackStatus::Playing),
        player("Spotify", PlaybackStatus::Paused),
    ];
    let chosen = |preferred| choose_player(&players, preferred).map(|p| p.identity.as_str());
    assert_eq!(chosen(Some("spotify")), Some("Spotify"));
    assert_eq!(chosen(Some("absent")), Some("mpv"));
    let data = Data {
        players: players.to_vec(),
        ..Data::default()
    };
    let request = media_request(&config("{}"), &data, &Click::Next).expect("request");
    assert_eq!(request.name, "org.mpris.MediaPlayer2.mpv");
    assert!(media_request(&config("{}"), &data, &Click::Submit).is_none());
}

#[test]
fn a_moving_position_is_not_a_change() {
    let mut data = Data::default();
    let mut current = player("mpv", PlaybackStatus::Playing);
    assert!(data.apply(Update::Players(vec![current.clone()])));
    current.position_us = 5_000_000;
    assert!(!data.apply(Update::Players(vec![current.clone()])));
    current.playback_status = PlaybackStatus::Paused;
    assert!(data.apply(Update::Players(vec![current])));
    assert!(data.apply(Update::Notes(Some(Notes::default()))));
    assert!(!data.apply(Update::Notes(Some(Notes::default()))));
}

#[test]
fn system_readings_parse_or_are_refused() {
    assert_eq!(
        parse_cpu("cpu  10 0 10 70 10 0 0 0\ncpu0 1"),
        Some((20, 100))
    );
    assert_eq!(parse_cpu("intr 1"), None);
    assert_eq!(
        parse_memory("MemTotal: 200 kB\nMemAvailable: 50 kB\n"),
        Some(75)
    );
    assert_eq!(parse_memory("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
    assert_eq!(lock_widgets::format_uptime(90_061), "1d 1h 1m");
    assert!(
        lock_widgets::run_bounded(
            &["sleep".into(), "5".into()],
            std::time::Duration::from_millis(100)
        )
        .is_err()
    );
}
#[test]
fn a_palette_file_replaces_the_tokens_or_leaves_them_all() {
    let root = std::env::temp_dir().join(format!("hearth-lock-palette-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(
        root.join("tokens.json"),
        r##"{"colors":{"primary":"#ff0000","text":"#ffffff"}}"##,
    )
    .expect("tokens");
    let file = root.join("scheme.json");
    let config = config(
        &json!({"palette":{"file":file,"object":"colours","colors":{"primary":"main"}}})
            .to_string(),
    );
    for (text, primary) in [
        (r#"{"colours":{"main":"00ff00"}}"#, [0.0, 1.0, 0.0, 1.0]),
        (r#"{"colours":{"main":"green"}}"#, [1.0, 0.0, 0.0, 1.0]),
        ("{", [1.0, 0.0, 0.0, 1.0]),
    ] {
        std::fs::write(&file, text).expect("scheme");
        let colors = lock_widgets::colors(&config, Some(&root));
        assert_eq!(colors["primary"], primary, "{text}");
        assert_eq!(colors["text"], [1.0; 4]);
    }
    std::fs::remove_dir_all(&root).expect("remove");
    assert!(lock_widgets::colors(&config, None).is_empty());
}

#[test]
fn a_backdrop_without_motion_is_a_still_picture() {
    let options = config(r#"{"backdrop":{"shader":"dream.wgsl","params":[0.3],"fps":900}}"#);
    let moving = options.backdrop.shader_node(true).expect("node");
    assert_eq!(moving["fps"], json!(60.0));
    assert_eq!(moving["progress"]["ms"], json!(2200.0));
    let still = options.backdrop.shader_node(false).expect("node");
    assert_eq!(still["fps"], json!(0.0));
    assert!(still.get("progress").is_none());
    assert!(config("{}").backdrop.shader_node(true).is_none());
    assert!(!config("{}").motion);
}
