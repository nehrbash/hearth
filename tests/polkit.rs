use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, Cursor},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use hearth::polkit::{
    self, AgentOptions, Conversation, Dialog, ENTRY_LIMIT, Form, Gesture, HelperEvent, LineBuffer,
    Outcome, Request, Response, View,
};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder},
    zvariant::{OwnedValue, Value},
};
use zeroize::Zeroizing;

#[derive(Default)]
struct FakeDialog {
    views: Vec<View>,
    responses: VecDeque<Option<Response>>,
}

impl Dialog for FakeDialog {
    fn show(&mut self, view: &View) -> Result<()> {
        self.views.push(view.clone());
        Ok(())
    }
    fn next(&mut self, _: Duration) -> Result<Option<Response>> {
        Ok(self.responses.pop_front().flatten())
    }
}

struct FakeHelper {
    events: VecDeque<HelperEvent>,
    answers: Arc<Mutex<Vec<String>>>,
}

impl Conversation for FakeHelper {
    fn next(&mut self, _: Duration) -> Result<Option<HelperEvent>> {
        Ok(self.events.pop_front())
    }
    fn respond(&mut self, secret: &str) -> Result<()> {
        self.answers.lock().expect("answers").push(secret.into());
        Ok(())
    }
}

fn prompt() -> HelperEvent {
    HelperEvent::Prompt {
        echo: false,
        text: "Password: ".into(),
    }
}

fn submit(text: &str) -> Option<Response> {
    Some(Response::Submit(Zeroizing::new(text.into())))
}

/// Runs a conversation in which each helper start replays the next script.
fn drive(
    dialog: &mut FakeDialog,
    scripts: Vec<Vec<HelperEvent>>,
    cancelled: bool,
    patience: Duration,
) -> (Outcome, Vec<String>, usize) {
    let answers = Arc::new(Mutex::new(Vec::new()));
    let mut scripts = VecDeque::from(scripts);
    let mut starts = 0;
    let outcome = polkit::converse(
        dialog,
        &mut || {
            starts += 1;
            let Some(events) = scripts.pop_front() else {
                bail!("no more helpers");
            };
            Ok(Box::new(FakeHelper {
                events: events.into(),
                answers: answers.clone(),
            }))
        },
        View::default(),
        &|| cancelled,
        Instant::now() + patience,
    );
    let answers = answers.lock().expect("answers").clone();
    (outcome, answers, starts)
}

const LONG: Duration = Duration::from_secs(5);

#[test]
fn only_the_helpers_success_authenticates() {
    let mut dialog = FakeDialog {
        responses: [submit("secret")].into(),
        ..FakeDialog::default()
    };
    let (outcome, answers, _) = drive(
        &mut dialog,
        vec![vec![prompt(), HelperEvent::Success]],
        false,
        LONG,
    );
    assert_eq!(outcome, Outcome::Authenticated);
    assert_eq!(answers, ["secret"]);
    assert!(
        dialog
            .views
            .iter()
            .any(|v| !v.busy && v.prompt == "Password")
    );
    assert!(
        dialog
            .views
            .iter()
            .all(|v| !format!("{v:?}").contains("secret"))
    );
}

#[test]
fn cancel_timeout_and_broken_helpers_deny() {
    let mut dialog = FakeDialog {
        responses: [Some(Response::Cancel)].into(),
        ..FakeDialog::default()
    };
    let (outcome, answers, _) = drive(&mut dialog, vec![vec![prompt()]], false, LONG);
    assert_eq!((outcome, answers.len()), (Outcome::Cancelled, 0));
    let (outcome, ..) = drive(&mut FakeDialog::default(), vec![vec![]], true, LONG);
    assert_eq!(outcome, Outcome::Cancelled);
    let (outcome, ..) = drive(
        &mut FakeDialog::default(),
        vec![vec![]],
        false,
        Duration::ZERO,
    );
    assert_eq!(outcome, Outcome::TimedOut);
    let (outcome, ..) = drive(&mut FakeDialog::default(), vec![], false, LONG);
    assert_eq!(outcome, Outcome::Failed);
}

#[test]
fn failures_retry_a_bounded_number_of_times() {
    let mut dialog = FakeDialog::default();
    let (outcome, _, starts) = drive(
        &mut dialog,
        vec![vec![HelperEvent::Failure]; 10],
        false,
        LONG,
    );
    assert_eq!((outcome, starts), (Outcome::Failed, 3));
    assert!(
        dialog
            .views
            .iter()
            .any(|v| v.error_is_error && !v.error.is_empty())
    );
}

#[test]
fn nothing_is_sent_to_the_helper_before_it_asks() {
    let mut dialog = FakeDialog {
        responses: [submit("early"), Some(Response::Cancel)].into(),
        ..FakeDialog::default()
    };
    let (_, answers, _) = drive(&mut dialog, vec![vec![]], false, LONG);
    assert!(answers.is_empty());
}

#[test]
fn askpass_returns_the_entry_or_nothing() -> Result<()> {
    let deadline = Instant::now() + LONG;
    let mut dialog = FakeDialog {
        responses: [None, submit("pw")].into(),
        ..FakeDialog::default()
    };
    let answer = polkit::ask(
        &mut dialog,
        "[sudo]\u{202e} password:\n",
        &|| false,
        deadline,
    )?;
    assert_eq!(answer.as_deref().map(String::as_str), Some("pw"));
    assert_eq!(dialog.views[0].body, "[sudo] password:");
    let mut dialog = FakeDialog {
        responses: [Some(Response::Cancel)].into(),
        ..FakeDialog::default()
    };
    assert!(polkit::ask(&mut dialog, "p", &|| false, deadline)?.is_none());
    let mut dialog = FakeDialog::default();
    assert!(polkit::ask(&mut dialog, "p", &|| false, Instant::now())?.is_none());
    Ok(())
}

#[test]
fn form_edits_submits_and_masks() {
    let mut form = Form::default();
    assert!(form.apply(Gesture::Text("abç")).is_none());
    assert_eq!(form.display(false).as_deref(), Some("•••"));
    assert_eq!(form.display(true).as_deref(), Some("abç"));
    let key = |name| Gesture::Key {
        node: "auth-entry-field",
        name,
        ctrl: false,
    };
    form.apply(key("BackSpace"));
    form.apply(Gesture::Text("d\ne"));
    form.apply(Gesture::Text("z\n"));
    assert_eq!(form.apply(key("Return")), submit("abz"));
    assert!(form.is_empty());
    form.apply(Gesture::Text(&"x".repeat(ENTRY_LIMIT)));
    form.apply(Gesture::Text("y"));
    assert_eq!(form.display(true).map(|s| s.len()), Some(ENTRY_LIMIT));
    form.apply(Gesture::Key {
        node: "auth-entry-field",
        name: "u",
        ctrl: true,
    });
    assert!(form.is_empty());
    let cancel = Gesture::Key {
        node: "auth-cancel",
        name: "Return",
        ctrl: false,
    };
    assert_eq!(form.apply(cancel), Some(Response::Cancel));
    form.busy = true;
    form.apply(Gesture::Text("late"));
    assert!(form.is_empty());
    assert!(form.apply(Gesture::Activate("auth-submit")).is_none());
    assert_eq!(
        form.apply(Gesture::Activate("auth-cancel")),
        Some(Response::Cancel)
    );
}

#[test]
fn only_a_changed_field_asks_for_a_redraw() {
    let mut form = Form::default();
    let key = |name| Gesture::Key {
        node: "auth-entry-field",
        name,
        ctrl: false,
    };
    assert!(!form.edit(key("BackSpace")).1);
    assert!(!form.edit(Gesture::Activate("auth-entry-field")).1);
    assert!(form.edit(Gesture::Text("a")).1);
    assert!(!form.edit(key("Left")).1);
    assert_eq!(form.edit(key("Return")), (submit("a"), true));
}

#[test]
fn only_the_placeholder_node_receives_the_entry() {
    let mut nodes = vec![
        serde_json::json!({"key":"auth-title","text":"t"}),
        serde_json::json!({"key":"auth-entry","text":"Password"}),
    ];
    polkit::set_entry(&mut nodes, None);
    assert_eq!(nodes[1]["text"], "Password");
    polkit::set_entry(&mut nodes, Some("••".into()));
    assert_eq!(nodes[1]["text"], "••");
    assert_eq!(nodes[0]["text"], "t");
}

#[test]
fn helper_lines_are_unescaped_and_framed() -> Result<()> {
    assert_eq!(
        polkit::parse_helper_line(b"PAM_PROMPT_ECHO_OFF Pass\\303\\251: "),
        Some(HelperEvent::Prompt {
            echo: false,
            text: "Passé: ".into()
        })
    );
    assert_eq!(
        polkit::parse_helper_line(b"PAM_ERROR_MSG a\\tb\\\\c"),
        Some(HelperEvent::Error("a\tb\\c".into()))
    );
    assert_eq!(
        polkit::parse_helper_line(b"SUCCESS"),
        Some(HelperEvent::Success)
    );
    assert_eq!(polkit::parse_helper_line(b"SUCCESSFUL"), None);
    let mut lines = LineBuffer::new(64);
    assert!(lines.read_from(&mut Cursor::new(b"one\ntwo\nthr"))?);
    assert_eq!(
        lines.next_line().as_deref().map(Vec::as_slice),
        Some(&b"one"[..])
    );
    assert_eq!(
        lines.next_line().as_deref().map(Vec::as_slice),
        Some(&b"two"[..])
    );
    assert!(lines.next_line().is_none());
    let mut long = LineBuffer::new(8);
    let mut source = Cursor::new(vec![b'a'; 10000]);
    long.read_from(&mut source)?;
    assert!(long.read_from(&mut source).is_err());
    Ok(())
}

fn identity(kind: &str, uid: u32) -> Result<polkit::Identity> {
    let value = OwnedValue::try_from(Value::from(uid))?;
    Ok((kind.into(), HashMap::from([("uid".to_owned(), value)])))
}

#[test]
fn identity_prefers_the_session_user() -> Result<()> {
    let list = [identity("unix-user", 0)?, identity("unix-user", 1000)?];
    assert_eq!(polkit::choose_identity(&list, 1000), Some(1000));
    assert_eq!(polkit::choose_identity(&list, 7), Some(0));
    assert_eq!(
        polkit::choose_identity(&[identity("unix-group", 1000)?], 1000),
        None
    );
    Ok(())
}

#[test]
fn a_second_prompt_cannot_take_the_lock() -> Result<()> {
    let path = std::env::temp_dir().join(format!("hearth-auth-lock-{}", std::process::id()));
    let first = polkit::try_lock(&path)?;
    assert!(first.is_some());
    assert!(polkit::try_lock(&path)?.is_none());
    drop(first);
    // A child another test is spawning holds the descriptor until it execs.
    let deadline = Instant::now() + LONG;
    while polkit::try_lock(&path)?.is_none() {
        assert!(Instant::now() < deadline, "the lock was not released");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::remove_file(path)?;
    Ok(())
}

struct Bus {
    child: Child,
    address: String,
}

impl Bus {
    fn new() -> Result<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        BufReader::new(child.stdout.take().expect("bus output")).read_line(&mut address)?;
        Ok(Self {
            child,
            address: address.trim().into(),
        })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Authority(Arc<Mutex<Option<String>>>);

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    fn register_authentication_agent(
        &self,
        _subject: (String, HashMap<String, OwnedValue>),
        _locale: &str,
        _object_path: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        *self.0.lock().expect("agent") = header.sender().map(ToString::to_string);
    }
    fn unregister_authentication_agent(
        &self,
        _subject: (String, HashMap<String, OwnedValue>),
        _object_path: &str,
    ) {
    }
}

fn begin(proxy: &Proxy<'_>, cookie: &str) -> zbus::Result<()> {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let details = HashMap::from([("polkit.caller-pid", "42")]);
    let identities = vec![("unix-user", HashMap::from([("uid", Value::from(uid))]))];
    proxy.call(
        "BeginAuthentication",
        &(
            "org.example.action",
            "Do a thing",
            "",
            details,
            cookie,
            identities,
        ),
    )
}

#[test]
fn agent_answers_only_polkit_and_cancel_denies() -> Result<()> {
    let bus = Bus::new()?;
    let registered = Arc::new(Mutex::new(None));
    let authority = Builder::address(bus.address.as_str())?
        .name("org.freedesktop.PolicyKit1")?
        .serve_at(
            "/org/freedesktop/PolicyKit1/Authority",
            Authority(registered.clone()),
        )?
        .build()?;
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Vec::<Request>::new()));
    let agent = {
        let (stop, seen, address) = (stop.clone(), seen.clone(), bus.address.clone());
        thread::spawn(move || {
            polkit::serve(
                AgentOptions {
                    address: Some(address),
                    session_id: Some("test".into()),
                    locale: "C".into(),
                },
                Box::new(move |request: &Request, cancelled: &AtomicBool| {
                    seen.lock().expect("seen").push(request.clone());
                    if request.cookie == "ok" {
                        return Outcome::Authenticated;
                    }
                    while !cancelled.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Outcome::Cancelled
                }),
                &stop,
            )
        })
    };
    let deadline = Instant::now() + LONG;
    let name = loop {
        if let Some(name) = registered.lock().expect("agent").clone() {
            break name;
        }
        assert!(Instant::now() < deadline, "agent never registered");
        thread::sleep(Duration::from_millis(10));
    };
    let target = |connection: &Connection| -> zbus::Result<Proxy<'static>> {
        Proxy::new(
            connection,
            name.clone(),
            polkit::AGENT_PATH,
            "org.freedesktop.PolicyKit1.AuthenticationAgent",
        )
    };
    let stranger = Builder::address(bus.address.as_str())?.build()?;
    assert!(begin(&target(&stranger)?, "ok").is_err());
    assert!(seen.lock().expect("seen").is_empty());

    begin(&target(&authority)?, "ok")?;
    {
        let seen = seen.lock().expect("seen");
        assert_eq!(seen[0].action_id, "org.example.action");
        assert_eq!(seen[0].message, "Do a thing");
        assert_eq!(seen[0].caller_pid, Some(42));
    }

    let waiting = {
        let proxy = target(&authority)?;
        thread::spawn(move || begin(&proxy, "wait"))
    };
    while seen.lock().expect("seen").len() < 2 {
        assert!(Instant::now() < deadline, "second request never started");
        thread::sleep(Duration::from_millis(5));
    }
    let _: () = target(&authority)?.call("CancelAuthentication", &("wait",))?;
    let denied = waiting.join().expect("caller");
    assert!(format!("{denied:?}").contains("PolicyKit1.Error.Cancelled"));

    stop.store(true, Ordering::SeqCst);
    agent.join().expect("agent")?;
    Ok(())
}
