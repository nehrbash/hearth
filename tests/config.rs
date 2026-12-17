use std::{ffi::OsString, fs, path::PathBuf};

use hearth::config::{CORE_COLORS, Config, PanelSurface, WorkerPolicy};

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("hearth-config-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("fixture directory");
        Self(path)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).expect("fixture file");
    }

    fn valid() -> Self {
        let dir = Self::new();
        dir.write("config.scm", "");
        dir
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tokens_json(skip: Option<&str>) -> String {
    let colors: Vec<String> = CORE_COLORS
        .iter()
        .filter(|name| Some(**name) != skip)
        .map(|name| format!("\"{name}\":\"#112233\""))
        .collect();
    format!(
        "{{\"colors\":{{{}}},\"spacing\":{{\"s\":4}}}}",
        colors.join(",")
    )
}

#[test]
fn explicit_root_is_canonical_and_missing_one_is_an_error() {
    let dir = Dir::valid();
    let link = dir.0.join("active");
    std::os::unix::fs::symlink(&dir.0, &link).expect("symlink");
    let config = Config::resolve_with(Some(&link), None, None).expect("resolves");
    assert_eq!(
        config.root(),
        Some(fs::canonicalize(&dir.0).expect("canon").as_path())
    );
    assert!(Config::resolve_with(Some(&dir.0.join("nope")), None, None).is_err());
}

#[test]
fn absent_default_is_neutral_and_broken_default_is_an_error() {
    let dir = Dir::new();
    let xdg = Some(OsString::from(&dir.0));
    let neutral = Config::resolve_with(None, xdg.clone(), None).expect("neutral");
    assert_eq!(neutral, Config::neutral());
    assert!(neutral.child_args().is_empty());
    assert_eq!(neutral.check().expect("check").panels, 0);

    fs::create_dir_all(dir.0.join("hearth/active")).expect("mkdir");
    assert!(Config::resolve_with(None, xdg.clone(), None).is_err());
    fs::write(dir.0.join("hearth/active/config.scm"), "").expect("config.scm");
    assert!(
        Config::resolve_with(None, xdg, None)
            .expect("sound")
            .root()
            .is_some()
    );
}

#[test]
fn dangling_default_is_an_error_and_home_is_the_fallback() {
    let dir = Dir::new();
    fs::create_dir_all(dir.0.join(".config/hearth")).expect("mkdir");
    std::os::unix::fs::symlink(dir.0.join("gone"), dir.0.join(".config/hearth/active"))
        .expect("symlink");
    assert!(Config::resolve_with(None, None, Some(OsString::from(&dir.0))).is_err());
}

#[test]
fn accessors_only_return_what_exists() {
    let dir = Dir::valid();
    fs::create_dir(dir.0.join("scheme")).expect("scheme");
    dir.write("panels.json", "{}");
    let config = Config::resolve_with(Some(&dir.0), None, None).expect("config");
    assert!(config.scheme_dir().is_some());
    assert!(config.panels_file().is_some());
    assert!(config.ccache_dir().is_none());
    assert!(config.assets_dir().is_none());
    assert!(config.workers_file().is_none());
}

#[test]
fn guile_env_prepends_config_before_toolkit_before_inherited() {
    let dir = Dir::valid();
    fs::create_dir(dir.0.join("scheme")).expect("scheme");
    fs::create_dir(dir.0.join("ccache")).expect("ccache");
    let config = Config::resolve_with(Some(&dir.0), None, None).expect("config");
    let env = config.guile_env_from(
        "/toolkit".as_ref(),
        Some("/inherited".into()),
        Some("/old-cc".into()),
    );
    let root = config.root().expect("root").to_owned();
    let load = std::env::split_paths(&env[0].1).collect::<Vec<_>>();
    assert_eq!(
        load,
        [root.join("scheme"), "/toolkit".into(), "/inherited".into()]
    );
    let compiled = std::env::split_paths(&env[1].1).collect::<Vec<_>>();
    assert_eq!(compiled, [root.join("ccache"), "/old-cc".into()]);

    let neutral = Config::neutral().guile_env_from("/toolkit".as_ref(), None, None);
    assert_eq!(neutral.len(), 1);
    assert_eq!(neutral[0].1, OsString::from("/toolkit"));
}

#[test]
fn valid_data_files_pass_check() {
    let dir = Dir::valid();
    dir.write(
        "panels.json",
        r#"{"audio":{"surface":"popout","max_width":420,"max_height":600},"cheatsheet":{"surface":"window","max_width":1240,"max_height":840}}"#,
    );
    dir.write("tokens.json", &tokens_json(None));
    dir.write(
        "workers.json",
        r#"{"tasks":{"argv":["bin/tasks","--x"],"policy":"resident"},"odd":{"argv":["/bin/true"],"policy":"on-demand"}}"#,
    );
    let config = Config::resolve_with(Some(&dir.0), None, None).expect("config");
    let report = config.check().expect("valid");
    assert_eq!((report.panels, report.colors, report.workers), (2, 12, 2));
    let panels = config.panels().expect("panels");
    assert_eq!(panels.0["audio"].surface, PanelSurface::Popout);
    let workers = config.workers().expect("workers");
    assert_eq!(workers.0["tasks"].policy, WorkerPolicy::Resident);
    let root = config.root().expect("root");
    assert_eq!(
        workers.0["tasks"].resolved_argv(root)[0],
        root.join("bin/tasks")
    );
    assert_eq!(
        workers.0["odd"].resolved_argv(root)[0],
        OsString::from("/bin/true")
    );
}

#[test]
fn malformed_data_files_fail_check() {
    let cases = [
        (
            "panels.json",
            r#"{"a":{"surface":"dock","max_width":1,"max_height":1}}"#,
        ),
        (
            "panels.json",
            r#"{"a":{"surface":"popout","max_width":0,"max_height":1}}"#,
        ),
        (
            "panels.json",
            r#"{"a":{"surface":"popout","max_width":9999,"max_height":1}}"#,
        ),
        (
            "panels.json",
            r#"{"a/b":{"surface":"popout","max_width":1,"max_height":1}}"#,
        ),
        (
            "panels.json",
            r#"{"a":{"surface":"popout","max_width":1,"max_height":1,"x":1}}"#,
        ),
        ("panels.json", "[]"),
        ("workers.json", r#"{"w":{"argv":[],"policy":"resident"}}"#),
        (
            "workers.json",
            r#"{"w":{"argv":["x"],"policy":"sometimes"}}"#,
        ),
        ("tokens.json", r#"{"colors":{}}"#),
    ];
    for (file, text) in cases {
        let dir = Dir::valid();
        dir.write(file, text);
        let config = Config::resolve_with(Some(&dir.0), None, None).expect("config");
        assert!(config.check().is_err(), "{file}: {text}");
    }
}

#[test]
fn tokens_need_the_core_set_and_valid_colours() {
    let dir = Dir::valid();
    dir.write("tokens.json", &tokens_json(Some("scrim")));
    let config = Config::resolve_with(Some(&dir.0), None, None).expect("config");
    assert!(config.tokens().is_err());
    dir.write(
        "tokens.json",
        &tokens_json(None).replace("#112233", "112233"),
    );
    assert!(config.tokens().is_err());
    dir.write(
        "tokens.json",
        &tokens_json(None).replace("\"s\":4", "\"s\":-1"),
    );
    assert!(config.tokens().is_err());
}
