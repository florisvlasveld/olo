//! Bluetooth: turn it on or off, look for devices, pair, connect and
//! forget them. Talks to BlueZ natively (`olo_system::bluetooth`): one
//! thread reads its state every second and a thread per action does the
//! slow parts (pairing can wait on the user typing a passkey), so the
//! window never waits. A pairing agent registered for this process puts
//! BlueZ's questions (passkeys, PINs) in the panel.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Child, Cx, ParentElement as _, Styled as _, ViewRef, WindowCx, div, metrics as m, px,
    widgets::{Button, CheckBox, Column, ColumnListView, EmptyState, ListModel, StringView, TextControl, TextField, TextFieldEvent},
};
use olo_sync::Mutex;
use olo_system::bluetooth::{self as bt, Agent, AgentEvent, Ask, Question, Status};

use crate::{Msg, PanelView, form::Ui, panel};

/// How long a search for devices runs.
const SEARCH: Duration = Duration::from_secs(30);

pub(crate) enum Request {
    Power(String, bool),
    Search(String),
}

#[derive(Default)]
pub(crate) struct Shared {
    /// None until first read; Err when BlueZ isn't running.
    pub(crate) status: Option<Result<Status, String>>,
    /// What's being done to which device ("Pairing…").
    pub(crate) doing: HashMap<String, &'static str>,
    pub(crate) question: Option<Question>,
    pub(crate) error: Option<String>,
}

/// (The Phone panel pairs through it too: one watcher and one agent.)
pub(crate) struct Link {
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) tx: Sender<Request>,
    proxy: olo_kit::Proxy,
}

/// Test data: this computer's adapter, two paired devices and one nearby.
const TEST_PHONE: &str = "Mira’s iPhone 17 Pro Max";

fn test_status() -> Status {
    let device = |name: &str, icon: &str, paired, connected, battery| bt::Device {
        path: format!("/org/bluez/hci0/{name}"),
        name: name.into(),
        address: "02:00:00:00:A1:02".into(),
        icon: icon.into(),
        named: true,
        paired,
        connected,
        trusted: paired,
        rssi: Some(-61),
        battery,
        modalias: None,
    };
    Status {
        adapter: Some(bt::Adapter {
            path: "/org/bluez/hci0".into(),
            name: "studio-laptop".into(),
            address: "02:00:00:00:A1:03".into(),
            powered: true,
            power_state: "on".into(),
            discoverable: false,
            discovering: true,
            class: 0x6c010c,
        }),
        devices: vec![
            // (A phone, connected: the row of buttons at its widest,
            // chosen as the panel opens so the lint lays it out.)
            device(TEST_PHONE, "phone", true, true, Some(80)),
            device("Sony WH-1000XM5 Wireless Noise Canceling Headphones", "audio-headset", true, true, Some(80)),
            device("Logitech MX Master 3S for Mac", "input-mouse", true, false, Some(45)),
            device("Keychron Q1 Pro QMK/VIA Wireless Custom Mechanical Keyboard", "input-keyboard", false, false, None),
            // The AirPods panel's test pair (their model and levels).
            bt::Device {
                address: "02:00:00:00:A1:01".into(),
                modalias: Some("bluetooth:v004Cp2024d215C".into()),
                ..device("Travel AirPods Pro (2nd generation) for the Office", "audio-headphones", true, true, None)
            },
        ],
    }
}

/// Made-up devices in place of this computer's: tests (the layout lint),
/// and a look headless (`OLO_BLUETOOTH_DEMO`, or the Phone panel's
/// `OLO_PHONE_DEMO`), so a picture shows nobody's own devices and no
/// button reaches the real adapter.
pub(crate) fn demo() -> bool {
    cfg!(test) || ["OLO_BLUETOOTH_DEMO", "OLO_PHONE_DEMO"].iter().any(|v| std::env::var_os(v).is_some())
}

/// BlueZ's watcher and pairing agent (one for the app), telling the
/// windows through `proxy` when anything changes.
pub(crate) fn link(proxy: olo_kit::Proxy) -> &'static Link {
    static LINK: OnceLock<Link> = OnceLock::new();
    LINK.get_or_init(|| {
        let shared: Arc<Mutex<Shared>> = Default::default();
        // Tests (the layout lint) and a look headless: an adapter and
        // devices named as long as real ones, and never the real adapter
        // (a search on it).
        if demo() {
            shared.lock().unwrap().status = Some(Ok(test_status()));
            return Link { shared, tx: channel().0, proxy };
        }
        let (tx, rx) = channel::<Request>();
        let (sh, out) = (shared.clone(), proxy.clone());
        std::thread::Builder::new()
            .name("bluetooth".into())
            .spawn(move || {
                let proxy = out;
                let agent = {
                    let (sh, proxy) = (sh.clone(), proxy.clone());
                    Agent::register(move |e| {
                        sh.lock().unwrap().question = match e {
                            AgentEvent::Ask(q) => Some(q),
                            AgentEvent::Cancel => None,
                        };
                        proxy.send(Msg::Redraw);
                    })
                };
                if let Err(e) = &agent {
                    tracing::warn!("bluetooth agent: {e}");
                }
                let mut searching: Option<(String, Instant)> = None;
                loop {
                    if let Some((adapter, at)) = &searching
                        && at.elapsed() > SEARCH
                    {
                        let _ = bt::stop_discovery(adapter);
                        searching = None;
                    }
                    let status = Some(bt::status().map_err(|e| e.to_string()));
                    let changed = {
                        let mut s = sh.lock().unwrap();
                        std::mem::replace(&mut s.status, status.clone()) != status
                    };
                    if changed {
                        proxy.send(Msg::Redraw);
                    }
                    let req = match rx.recv_timeout(Duration::from_secs(1)) {
                        Ok(r) => r,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    let r = match req {
                        Request::Power(adapter, on) => bt::set_powered(&adapter, on).map_err(|e| (e, "Bluetooth couldn't be turned on or off.")),
                        Request::Search(adapter) => {
                            let r = bt::start_discovery(&adapter);
                            searching = Some((adapter, Instant::now()));
                            // Already searching is fine.
                            r.or_else(|e| if e.to_string().contains("InProgress") { Ok(()) } else { Err(e) }).map_err(|e| (e, "Couldn't search for devices."))
                        }
                    };
                    sh.lock().unwrap().error = r.err().map(|(e, what)| {
                        tracing::warn!("bluez: {e}");
                        olo_kit::words::tr(what).to_owned()
                    });
                    proxy.send(Msg::Redraw);
                }
                drop(agent);
            })
            .expect("thread");
        Link { shared, tx, proxy }
    })
}

/// Do something slow to a device on its own thread.
pub(crate) fn act(link: &'static Link, device: String, doing: &'static str, failed: &'static str, f: impl FnOnce(&str) -> olo_system::Result<()> + Send + 'static) {
    link.shared.lock().unwrap().doing.insert(device.clone(), doing);
    link.proxy.send(Msg::Redraw);
    std::thread::spawn(move || {
        let r = f(&device);
        let mut s = link.shared.lock().unwrap();
        s.doing.remove(&device);
        if s.question.as_ref().is_some_and(|q| q.path == device) {
            s.question = None;
        }
        s.error = r.err().map(|e| {
            tracing::warn!("bluez: {e}");
            olo_kit::words::tr(failed).to_owned()
        });
        drop(s);
        link.proxy.send(Msg::Redraw);
    });
}

pub(crate) fn cancel_pairing(device: String) {
    std::thread::spawn(move || {
        let _ = bt::cancel_pairing(&device);
    });
}

/// Answers BlueZ's question (None: no), and clears the code typed.
fn answer(link: &'static Link, typed: ViewRef<TextField>, a: Option<String>, cx: &mut WindowCx) {
    if let Some(q) = link.shared.lock().unwrap().question.take() {
        q.answer(a);
    }
    typed.update(cx, |f, cx| f.set_text("", cx));
}

pub struct State {
    list: ListModel,
    /// The selected device's path (the list reorders).
    selected: Option<String>,
    /// A search was started when the panel first showed.
    searched: bool,
    /// What's typed for a PIN or passkey.
    typed: Child<TextField>,
    link: &'static Link,
}

impl State {
    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let link = link(olo_kit::proxy());
        let typed = crate::form::text_field(cx, |f| f);
        // Return answers with the code.
        cx.subscribe(&typed, move |v: &mut PanelView, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered)
                && let panel::State::Bluetooth(st) = &v.state
            {
                let code = st.typed.read(cx).text().to_owned();
                if !code.is_empty() {
                    answer(link, st.typed.downgrade(), Some(code), cx);
                }
            }
        });
        // (Tests: the phone chosen, whose buttons are the most there
        // are. The panel went out with its last button cut off because
        // the lint only ever saw it with nothing chosen.)
        let selected = demo().then(|| format!("/org/bluez/hci0/{TEST_PHONE}"));
        State { list: ListModel::new(false), selected, searched: false, typed, link }
    }
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Bluetooth(st) => Some(st),
        _ => None,
    }
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    let link = st.link;
    let (status, doing, error) = {
        let sh = link.shared.lock().unwrap();
        (sh.status.clone(), sh.doing.clone(), sh.error.clone())
    };
    let status = match status {
        None => return ui.add(EmptyState::new("Looking for Bluetooth…").icon("bluetooth")),
        Some(Err(_)) => return ui.add(EmptyState::new("The Bluetooth service (bluetoothd) isn't running.").icon("bluetooth")),
        Some(Ok(s)) => s,
    };
    let Some(adapter) = status.adapter.clone() else {
        ui.add(EmptyState::new("There's no Bluetooth adapter.").icon("bluetooth"));
        return;
    };
    if adapter.powered && !st.searched {
        st.searched = true;
        let _ = link.tx.send(Request::Search(adapter.path.clone()));
    }

    let text = if adapter.powered { olo_kit::tr!("This computer is “{}”.", adapter.name) } else { olo_kit::words::tr("Off").to_owned() };
    let path = adapter.path.clone();
    ui.add(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING * 3.0))
            .child(CheckBox::new("Bluetooth", adapter.powered).on_toggle(move |on, _| {
                let _ = link.tx.send(Request::Power(path.clone(), *on));
            }))
            .child(StringView::new(text).dim(true).wrap(true)),
    );
    // A controller that doesn't answer: nothing would connect (AirPods
    // sat at Connecting…, Ben, 2026-11-09), and turning it off and on
    // doesn't reach it. Olo Doctor starts its hardware again.
    if adapter.not_answering() {
        ui.add(
            olo_kit::widgets::Banner::new(
                olo_kit::widgets::Tone::Failure,
                "Bluetooth's hardware isn't answering",
                "Nothing connects until it starts again. Olo Doctor restarts it (it asks for your password).",
            )
            .trailing(olo_kit::widgets::Button::new("Open Olo Doctor").on_click(|_, _| {
                let _ = olo_xdg::spawn_detached("olo-doctor");
            })),
        );
    }
    if !adapter.powered {
        return;
    }

    question(ui, st);

    let devs: Vec<bt::Device> = status.devices.iter().filter(|d| d.named || d.paired).cloned().collect();
    // AirPods: their model as the kind, and each bud's level.
    let (pods, _) = crate::airpods::current(ui.cx);
    let pods_of = |d: &bt::Device| d.modalias.as_deref().is_some_and(olo_system::airpods::is_airpods).then(|| pods.by_address(&d.address).cloned()).flatten();
    let pods_rows: Vec<Option<olo_protocol::airpods::AirPods>> = devs.iter().map(pods_of).collect();
    let at = st.selected.as_ref().and_then(|s| devs.iter().position(|d| d.path == *s));
    {
        let mut l = st.list.state_mut();
        l.selected.clear();
        if let Some(i) = at {
            l.select(i);
        }
    }
    let columns = vec![Column::new("Device", 320.0), Column::new("Type", 170.0), Column::new("Status", 200.0)];
    let (cells, doing2) = (devs.clone(), doing.clone());
    let paths: Vec<String> = devs.iter().map(|d| d.path.clone()).collect();
    let model = st.list.clone();
    let pick = ui.on_view(move |v, _: &(), cx| {
        let row = model.state().single();
        if let Some(st) = state_of(v) {
            st.selected = row.and_then(|i| paths.get(i).cloned());
        }
        cx.notify();
    });
    let picked = at.and_then(|i| devs.get(i)).cloned();
    // A double click (or Return) pairs or connects, as the button would.
    let open = {
        let devices = devs.clone();
        move |index: &usize, _: &mut WindowCx| {
            if let Some(d) = devices.get(*index)
                && !doing2.contains_key(&d.path)
                && !d.connected
            {
                if d.paired {
                    act(link, d.path.clone(), "Connecting…", "The device didn't connect.", bt::connect);
                } else {
                    act(link, d.path.clone(), "Pairing…", "Pairing didn't work.", bt::pair);
                }
            }
        }
    };
    let doing3 = doing.clone();
    let rows = pods_rows.clone();
    let list = ColumnListView::new(ui.cx, "bt-devices", &st.list, columns, devs.len(), move |_: &PanelView, cell, g| {
        let d = &cells[cell.row];
        let pod = rows[cell.row].as_ref();
        match cell.column {
            0 => cell.text(g, d.name.clone()),
            // (Words the list paints itself: asked for here. A device's
            // kind is the system's word for it, a model its maker's.)
            1 => cell.text(g, pod.map_or(olo_kit::words::tr(d.kind()).to_owned(), |p| p.model.split(" (").next().unwrap_or("AirPods").to_owned())),
            _ => {
                let tr = olo_kit::words::tr;
                let text = match (doing3.get(&d.path), d.connected, d.paired) {
                    (Some(doing), ..) => tr(doing).to_owned(),
                    (None, true, _) if pod.and_then(|p| p.lowest()).is_some() => olo_kit::tr!("Connected, {}%", pod.and_then(|p| p.lowest()).unwrap_or(0)),
                    (None, true, _) => d.battery.map_or(tr("Connected").to_owned(), |b| olo_kit::tr!("Connected, {}%", b)),
                    (None, false, true) => tr("Paired").to_owned(),
                    // (Seen, and nothing more: said, where an empty
                    // cell among the others read as a state not known.
                    // Astra's look, 2026-11-20.)
                    _ => tr("Not paired").to_owned(),
                };
                cell.text(g, text);
            }
        }
    })
    .on_select(move |_window, cx| pick(&(), cx))
    .on_open(open);
    ui.add(div().flex_1().min_h(px(90.0)).child(list));

    let label = if adapter.discovering { "Searching…" } else { "Search" };
    let path = adapter.path.clone();
    let mut row = div().flex().flex_row().flex_wrap().items_center().gap(px(m::SPACING)).child(Button::new(label).enabled(!adapter.discovering).on_click(move |_, _| {
        let _ = link.tx.send(Request::Search(path.clone()));
    }));
    match picked {
        None => {
            if devs.is_empty() {
                row = row.child(StringView::new("Put a device in pairing mode to see it here.").dim(true));
            }
        }
        Some(d) => {
            let busy = doing.contains_key(&d.path);
            let p = d.path.clone();
            row = if !d.paired {
                row.child(Button::new("Pair").default(true).enabled(!busy).on_click(move |_, _| act(link, p.clone(), "Pairing…", "Pairing didn't work.", bt::pair)))
            } else if d.connected {
                row.child(Button::new("Disconnect").enabled(!busy).on_click(move |_, _| act(link, p.clone(), "Disconnecting…", "The device couldn't be disconnected.", bt::disconnect)))
            } else {
                row.child(Button::new("Connect").default(true).enabled(!busy).on_click(move |_, _| act(link, p.clone(), "Connecting…", "The device didn't connect.", bt::connect)))
            };
            if d.paired {
                let (adapter, p) = (adapter.path.clone(), d.path.clone());
                row = row.child(Button::new("Remove").enabled(!busy).on_click(move |_, _| {
                    let adapter = adapter.clone();
                    act(link, p.clone(), "Removing…", "The device couldn't be removed.", move |dev| bt::remove(&adapter, dev));
                }));
            }
            if d.paired && d.modalias.as_deref().is_some_and(olo_system::airpods::is_airpods) {
                row = row.child(Button::new("AirPods Preferences…").on_click(move |_, _cx| {
                    crate::prefs().open("airpods");
                }));
            }
            // A phone: its messages and codes are the Phone panel's
            // (another pairing than this one: its own steps).
            if d.icon == "phone" {
                row = row.child(Button::new("Phone Preferences…").on_click(move |_, _cx| {
                    crate::prefs().open("phone");
                }));
            }
            if busy && doing.get(&d.path) == Some(&"Pairing…") {
                let p = d.path.clone();
                row = row.child(Button::new("Cancel").on_click(move |_, _| cancel_pairing(p.clone())));
            }
        }
    }
    ui.add(row);
    if let Some(e) = error {
        ui.label(e);
    }
    // app_server tells headphones whether music plays and sends their play
    // and pause to the player (`olo_system::media::Remote::headphones`).
    ui.check("Pause music when you take your headphones off", ui.s.headphones_pause(), |s, on| s.headphones_pause = Some(on));
    ui.apart_last(m::SECTION, m::SPACING);
    ui.note("For headphones that sense when you wear them. Music plays again when you put them back on.");
}

/// BlueZ's question for a pairing in progress, with its answers.
fn question(ui: &mut Ui, st: &mut State) {
    let link = st.link;
    let (q_text, typed, only_ok, path) = {
        let sh = link.shared.lock().unwrap();
        let Some(q) = &sh.question else { return };
        let (text, typed) = match &q.ask {
            Ask::Confirm(n) => (olo_kit::tr!("Does “{}” show {}?", q.device, format!("{n:06}")), false),
            Ask::ShowPasskey(n) => (olo_kit::tr!("Type {} on “{}”, then press Return.", format!("{:06}", n), q.device), false),
            Ask::ShowPin(p) => (olo_kit::tr!("Type {} on “{}”, then press Return.", p, q.device), false),
            Ask::EnterPin => (olo_kit::tr!("Type the PIN for “{}” (often 0000).", q.device), true),
            Ask::EnterPasskey => (olo_kit::tr!("Type the passkey shown by “{}”.", q.device), true),
            Ask::Authorize => (olo_kit::tr!("“{}” wants to pair with this computer.", q.device), false),
        };
        (text, typed, matches!(q.ask, Ask::ShowPasskey(_) | Ask::ShowPin(_)), q.path.clone())
    };
    let field = st.typed.downgrade();
    let code = st.typed.read(ui.cx).text().to_owned();
    let typed_field = &st.typed;
    ui.bbox("Pairing", |ui| {
        ui.label(q_text);
        if typed {
            ui.add(TextControl::new(ui.cx, typed_field).label("Code:").divider(72.0));
        }
        let mut row = div().flex().flex_row().gap(px(m::SPACING));
        if only_ok {
            row = row.child(Button::new("Cancel").on_click(move |_, cx| {
                cancel_pairing(path.clone());
                answer(link, field, None, cx);
            }));
        } else {
            let pair = ui.on_click_view(move |v, cx| {
                if let Some(st) = state_of(v) {
                    let code = st.typed.read(cx).text().to_owned();
                    answer(link, st.typed.downgrade(), Some(code), cx);
                }
            });
            row = row
                .child(Button::new(if typed { "Cancel" } else { "Reject" }).on_click(move |_, cx| answer(link, field, None, cx)))
                .child(Button::new(if typed { "Pair" } else { "Accept" }).default(true).enabled(!typed || !code.is_empty()).on_click(pair));
        }
        ui.add(row);
    });
}
