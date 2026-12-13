//! macOS pairing. Only the AppKit thread owns controls. Each window has
//! its own CLI jobs, independent of catalog fetches and proxy controls.
mod digits;
mod session;
use digits::Digits;

use super::{machine_label, Action, PairDialog, Waker};
use crate::discovery::types::{JoinCandidate, PairShown, PairState, PairStatusReport, Source};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject, Sel},
    sel, DefinedClass as _, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSAlert, NSAlertSecondButtonReturn, NSApplication, NSBackingStoreType, NSButton, NSColor,
    NSControl, NSControlTextEditingDelegate, NSFont, NSMenu, NSPasteboard, NSPasteboardTypeString,
    NSPopUpButton, NSProgressIndicator, NSProgressIndicatorStyle, NSTextAlignment, NSTextField,
    NSTextFieldDelegate, NSTextView, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use session::{Job, Join};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};
use tokio::sync::oneshot;

enum Event {
    Show,
    Pair,
    Edited,
    Close,
    Address,
    Copy,
    Nearby(Vec<JoinCandidate>),
    Joined(Join),
    Shown(PairShown),
    Progress(PairStatusReport),
    Ended(PairStatusReport),
    Error(String),
}

#[derive(Clone)]
struct Events {
    tx: Sender<Event>,
    wake: Waker,
}
impl Events {
    fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            (self.wake)();
        }
    }
}

struct Controls {
    events: Events,
    digits: Digits,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PorchPairingTarget"]
    #[ivars = Controls]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}
    unsafe impl NSTextFieldDelegate for Target {}
    unsafe impl NSControlTextEditingDelegate for Target {
        #[unsafe(method(controlTextDidChange:))]
        fn edited(&self, note: &NSNotification) {
            let controls = self.ivars();
            if let Some(i) = note.object().and_then(|o| o.downcast::<NSControl>().ok()).and_then(|c| controls.digits.index(&c)) {
                controls.digits.edit(i);
            }
            controls.events.send(Event::Edited);
        }

        #[unsafe(method(control:textView:doCommandBySelector:))]
        unsafe fn command(&self, control: &NSControl, _: &NSTextView, action: Sel) -> bool {
            let controls = self.ivars();
            match controls.digits.index(control) {
                Some(i) if action == sel!(deleteBackward:) => {
                    controls.digits.backspace(i);
                    controls.events.send(Event::Edited);
                    true
                }
                Some(i) if action == sel!(moveLeft:) => {
                    controls.digits.focus(i.saturating_sub(1));
                    true
                }
                Some(i) if action == sel!(moveRight:) => {
                    controls.digits.focus(i + 1);
                    true
                }
                _ => false,
            }
        }
    }
    unsafe impl NSWindowDelegate for Target {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _: &NSWindow) -> bool {
            self.ivars().events.send(Event::Close);
            false
        }
    }
    impl Target {
        #[unsafe(method(showCode:))]
        fn show_code(&self, _: &AnyObject) { self.ivars().events.send(Event::Show); }
        #[unsafe(method(join:))]
        fn join(&self, _: &AnyObject) { self.ivars().events.send(Event::Pair); }
        #[unsafe(method(closePairing:))]
        fn close_pairing(&self, _: &AnyObject) { self.ivars().events.send(Event::Close); }
        #[unsafe(method(toggleAddress:))]
        fn toggle_address(&self, _: &AnyObject) { self.ivars().events.send(Event::Address); }
        #[unsafe(method(copyCode:))]
        fn copy_code(&self, _: &AnyObject) { self.ivars().events.send(Event::Copy); }
    }
);

/// Accessory apps have no Edit menu by default. Route the standard
/// shortcuts to the first responder, including the text field editor.
fn shortcuts(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let menu = app.mainMenu().unwrap_or_else(|| NSMenu::new(mtm));
    if menu.itemWithTitle(&s("Edit")).is_some() {
        return;
    }
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), &s("Edit"));
    unsafe {
        let item = menu.addItemWithTitle_action_keyEquivalent(&s("Edit"), None, &s(""));
        item.setSubmenu(Some(&edit));
        for (title, action, key) in [
            ("Cut", sel!(cut:), "x"),
            ("Copy", sel!(copy:), "c"),
            ("Paste", sel!(paste:), "v"),
            ("Select All", sel!(selectAll:), "a"),
            ("Close", sel!(performClose:), "w"),
        ] {
            edit.addItemWithTitle_action_keyEquivalent(&s(title), Some(action), &s(key));
        }
    }
    app.setMainMenu(Some(&menu));
}

const WIDTH: f64 = 366.;
const HEIGHT: f64 = 152.;
const BUTTON_TOP: f64 = HEIGHT - 47.;
fn s(text: &str) -> Retained<NSString> {
    NSString::from_str(text)
}
fn frame(x: f64, top: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, HEIGHT - top - h), NSSize::new(w, h))
}
fn label(view: &NSView, text: &str, top: f64, height: f64) -> Retained<NSTextField> {
    let field = NSTextField::wrappingLabelWithString(&s(text), view.mtm());
    field.setFrame(frame(22., top, WIDTH - 44., height));
    field.setAlignment(NSTextAlignment::Center);
    field.setTextColor(Some(&NSColor::secondaryLabelColor()));
    view.addSubview(&field);
    field
}
fn heading(view: &NSView, text: &str, top: f64) {
    let title = label(view, text, top, 44.);
    title.setFont(Some(&NSFont::boldSystemFontOfSize(17.)));
    title.setTextColor(Some(&NSColor::labelColor()));
    title.setToolTip(Some(&s(text)));
}
/// Text fields report edits to the target and pair on Return.
fn wire(field: &NSTextField, target: &Target) {
    unsafe {
        field.setDelegate(Some(ProtocolObject::from_ref(target)));
        field.setTarget(Some(target));
        field.setAction(Some(sel!(join:)));
    }
}
/// A push button in the bottom row.
fn button(
    view: &NSView,
    target: &Target,
    title: &str,
    action: Sel,
    x: f64,
    w: f64,
) -> Retained<NSButton> {
    let button = unsafe {
        NSButton::buttonWithTitle_target_action(&s(title), Some(target), Some(action), view.mtm())
    };
    button.setFrame(frame(x, BUTTON_TOP, w, 32.));
    view.addSubview(&button);
    button
}
/// A borderless button at the bottom left.
fn link(view: &NSView, target: &Target, title: &str, action: Sel) -> Retained<NSButton> {
    let link = button(view, target, title, action, 12., 105.);
    link.setBordered(false);
    link.setContentTintColor(Some(&NSColor::linkColor()));
    link
}
fn cancel(view: &NSView, target: &Target, x: f64) {
    button(view, target, "Cancel", sel!(closePairing:), x, 84.).setKeyEquivalent(&s("\u{1b}"));
}

const SHARING: &str = "Shares apps with all paired devices";

struct Form {
    view: Retained<NSView>,
    pair: Retained<NSButton>,
    address: Retained<NSTextField>,
    toggle: Retained<NSButton>,
    choice: Retained<NSPopUpButton>,
    candidates: Vec<JoinCandidate>,
    target: Option<JoinCandidate>,
    error: Retained<NSTextField>,
}
impl Form {
    fn new(target: &Target, device: Option<JoinCandidate>) -> Self {
        let mtm = target.mtm();
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame(0., 0., WIDTH, HEIGHT));
        let choice = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            frame(22., 32., WIDTH - 44., 32.),
            false,
        );
        choice.setHidden(true);
        view.addSubview(&choice);
        target.ivars().digits.install(&view, target);
        cancel(&view, target, 154.);
        let pair = button(&view, target, "Pair", sel!(join:), 246., 100.);
        pair.setKeyEquivalent(&s("\r"));
        pair.setEnabled(false);
        let address =
            NSTextField::initWithFrame(NSTextField::alloc(mtm), frame(32., 35., WIDTH - 64., 25.));
        address.setPlaceholderString(Some(&s("Device name or IP address")));
        address.setAlignment(NSTextAlignment::Center);
        address.setUsesSingleLineMode(true);
        address.setHidden(true);
        wire(&address, target);
        view.addSubview(&address);
        let toggle = link(&view, target, "Address…", sel!(toggleAddress:));
        let error = label(&view, SHARING, 72., 33.);
        error.setFont(Some(&NSFont::systemFontOfSize(12.)));
        Self {
            view,
            pair,
            address,
            toggle,
            choice,
            candidates: vec![],
            target: device,
            error,
        }
    }
    fn message(&self, text: &str) {
        let (text, color) = if text.is_empty() {
            (SHARING, NSColor::secondaryLabelColor())
        } else {
            (text, NSColor::systemRedColor())
        };
        self.error.setStringValue(&s(text));
        self.error.setTextColor(Some(&color));
        self.error.setToolTip(Some(&s(text)));
    }
    fn layout(&self) {
        let manual = !self.address.isHidden();
        let multiple = self.candidates.len() > 1 && !manual;
        self.choice.setHidden(!multiple);
        self.toggle
            .setTitle(&s(if manual { "Back" } else { "Address…" }));
        // Keep the input at the top when a device picker or address is needed.
        let extra = if manual || multiple { 38. } else { 0. };
        if let Some(window) = self.view.window() {
            window.setContentSize(NSSize::new(WIDTH, HEIGHT + extra));
        }
    }
    fn manual(&self, on: bool) {
        self.address.setHidden(!on);
        self.layout();
    }
    fn suggestions(&mut self, candidates: Vec<JoinCandidate>) {
        self.candidates = candidates;
        if self.candidates.len() > 1 {
            self.choice.removeAllItems();
            self.choice.addItemWithTitle(&s("Choose a device…"));
            for candidate in &self.candidates {
                let name = machine_label(&candidate.name);
                let duplicate = self
                    .candidates
                    .iter()
                    .filter(|c| machine_label(&c.name) == name)
                    .count()
                    > 1;
                let title = if duplicate || candidate.source == Source::Lan {
                    format!("{name} ({})", session::address(&candidate.endpoint))
                } else {
                    name.to_owned()
                };
                self.choice.addItemWithTitle(&s(&title));
            }
        }
        self.layout();
    }
    /// The `--host` to join: typed, preselected or picked. Empty finds it.
    fn host(&self) -> Option<String> {
        if !self.address.isHidden() {
            let value = session::address(&self.address.stringValue().to_string()).to_owned();
            return Some(value).filter(|v| !v.is_empty());
        }
        let picked = usize::try_from(self.choice.indexOfSelectedItem() - 1).ok();
        let device = match (&self.target, self.candidates.len()) {
            (Some(device), _) => Some(device),
            (None, 0 | 1) => self.candidates.first(),
            _ => self.candidates.get(picked?),
        };
        Some(device.map_or("", |c| session::address(&c.endpoint)).into())
    }
}

struct Invitation {
    code: String,
    endpoint: String,
    timer: Retained<NSTextField>,
    details: Retained<NSTextField>,
    toggle: Retained<NSButton>,
    copy: Retained<NSButton>,
    expanded: bool,
}
impl Invitation {
    fn toggle_details(&mut self) {
        self.expanded = !self.expanded;
        let (text, toggle, copy) = if self.expanded {
            let address = session::address(&self.endpoint);
            let text = format!("{address}\nporch pair {}\n{SHARING}", self.code);
            (text, "Hide details", "Copy command")
        } else {
            (String::new(), "Details", "Copy code")
        };
        self.timer.setHidden(self.expanded);
        self.details.setHidden(!self.expanded);
        self.details.setStringValue(&s(&text));
        self.details.setSelectable(self.expanded);
        self.toggle.setTitle(&s(toggle));
        self.copy.setTitle(&s(copy));
    }
    fn countdown(&self, seconds: u64) {
        let (min, sec) = (seconds / 60, seconds % 60);
        self.timer
            .setStringValue(&s(&format!("Expires in {min}:{sec:02}")));
    }
}

enum Page {
    Form,
    Joining,
    Busy,
    Showing(Invitation),
    Result,
}

pub struct PairingWindow {
    window: Retained<NSWindow>,
    target: Retained<Target>,
    events: Receiver<Event>,
    cli: PathBuf,
    form: Form,
    page: Page,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    closing: bool,
}
impl PairingWindow {
    pub fn new(cli: PathBuf, wake: Waker, dialog: PairDialog) -> Self {
        let mtm = MainThreadMarker::new().expect("menu runs on the main thread");
        shortcuts(mtm);
        let (tx, events) = mpsc::channel();
        let this = Target::alloc(mtm).set_ivars(Controls {
            events: Events { tx, wake },
            digits: Digits::new(mtm),
        });
        let target: Retained<Target> = unsafe { msg_send![super(this), init] };
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame(0., 0., WIDTH, HEIGHT),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        let (title, device) = match &dialog {
            PairDialog::Show => ("Pairing code".to_owned(), None),
            PairDialog::Enter(Some(c)) => (format!("Pair with {}", c.name), Some(c.clone())),
            PairDialog::Enter(None) => ("Enter pairing code".to_owned(), None),
        };
        window.setTitle(&s(&title));
        let form = Form::new(&target, device);
        window.center();
        let mut this = Self {
            window,
            form,
            events,
            target,
            cli,
            page: Page::Form,
            stop: None,
            worker: None,
            closing: false,
        };
        match dialog {
            PairDialog::Show => this.start_host(),
            PairDialog::Enter(device) => {
                this.form("");
                if device.is_none() {
                    Job::Nearby.start(this.cli.clone(), this.target.ivars().events.clone());
                }
            }
        }
        this
    }
    pub fn show(&mut self) {
        if matches!(self.page, Page::Joining) {
            self.closing = false;
        }
        #[allow(deprecated)]
        NSApplication::sharedApplication(self.window.mtm()).activateIgnoringOtherApps(true);
        self.window.makeKeyAndOrderFront(None);
        if matches!(self.page, Page::Form) {
            self.target.ivars().digits.focus(0);
        }
    }
    fn form(&mut self, message: &str) {
        self.page = Page::Form;
        self.form.message(message);
        self.window.setContentView(Some(&self.form.view));
        self.target.ivars().digits.focus(0);
        self.form.layout();
    }
    fn busy(&self, message: &str) {
        let view = NSView::new(self.window.mtm());
        self.window.setContentSize(NSSize::new(WIDTH, HEIGHT));
        let spinner = NSProgressIndicator::new(self.window.mtm());
        spinner.setStyle(NSProgressIndicatorStyle::Spinning);
        spinner.setFrame(frame(167., 40., 32., 32.));
        view.addSubview(&spinner);
        unsafe { spinner.startAnimation(None) };
        heading(&view, message, 86.);
        self.window.setContentView(Some(&view));
    }
    fn start_host(&mut self) {
        let (stop, rx) = oneshot::channel();
        self.page = Page::Busy;
        self.busy("Preparing code…");
        self.worker =
            Some(Job::Host(rx).start(self.cli.clone(), self.target.ivars().events.clone()));
        self.stop = Some(stop);
    }
    fn invitation(&mut self, shown: PairShown) {
        let view = NSView::new(self.window.mtm());
        let code = shown.code;
        let digits = label(&view, &format!("{} {}", &code[..3], &code[3..]), 10., 50.);
        digits.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(38., 0.35)));
        digits.setTextColor(Some(&NSColor::labelColor()));
        digits.setSelectable(true);
        let timer = label(&view, "", 66., 22.);
        let details = label(&view, "", 58., 46.);
        details.setFont(Some(&NSFont::systemFontOfSize(11.)));
        details.setHidden(true);
        let toggle = link(&view, &self.target, "Details", sel!(toggleAddress:));
        cancel(&view, &self.target, 116.);
        let copy = button(
            &view,
            &self.target,
            "Copy code",
            sel!(copyCode:),
            208.,
            140.,
        );
        let invite = Invitation {
            code,
            endpoint: shown.endpoint,
            timer,
            details,
            toggle,
            copy,
            expanded: false,
        };
        invite.countdown(shown.expires_in);
        self.page = Page::Showing(invite);
        self.window.setContentView(Some(&view));
    }
    fn result(&mut self, title: &str, detail: &str, retry: bool) {
        self.page = Page::Result;
        let view = NSView::new(self.window.mtm());
        heading(&view, title, 13.);
        label(&view, detail, 55., 50.).setToolTip(Some(&s(detail)));
        let (close, t) = (sel!(closePairing:), &*self.target);
        if retry {
            button(&view, t, "Close", close, 50., 100.);
            button(&view, t, "Show a new code", sel!(showCode:), 155., 161.);
        } else {
            button(&view, t, "Done", close, 131., 104.).setKeyEquivalent(&s("\r"));
        }
        self.window.setContentView(Some(&view));
    }
    fn paired(&mut self, name: &str, commands: &Sender<Action>) {
        let _ = commands.send(Action::Refresh);
        self.result(
            &format!("Paired with {}", machine_label(name)),
            "Find their apps in the Porch menu.",
            false,
        );
    }
    fn start_join(&mut self) {
        let Some(code) = self.target.ivars().digits.code() else {
            self.form.message("Enter all six digits.");
            self.target.ivars().digits.focus(0);
            return;
        };
        let Some(host) = self.form.host() else {
            self.form.message("Choose a device or enter its address.");
            return;
        };
        self.page = Page::Joining;
        self.busy("Connecting…");
        Job::Join(code, host).start(self.cli.clone(), self.target.ivars().events.clone());
    }

    /// Return true once this window can be discarded.
    pub fn tick(&mut self, commands: &Sender<Action>) -> bool {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Close => {
                    if let Some(stop) = self.stop.take() {
                        self.closing = true;
                        let _ = stop.send(());
                        self.busy("Closing code…");
                    } else if matches!(self.page, Page::Joining) {
                        // The exchange might already have committed. Let it
                        // finish and refresh the menu even if the user leaves.
                        self.closing = true;
                        self.window.orderOut(None);
                    } else if !self.closing {
                        self.window.close();
                        return true;
                    }
                }
                Event::Ended(report) => {
                    self.stop = None;
                    self.worker = None;
                    if self.closing {
                        self.window.close();
                        let _ = commands.send(Action::Refresh);
                        return true;
                    }
                    let name = report.peer.as_ref().map_or("device", |p| p.name.as_str());
                    match report.state {
                        PairState::Paired => self.paired(name, commands),
                        PairState::Accepted => {
                            let _ = commands.send(Action::Refresh);
                            self.result("Code accepted", &format!("{} hasn’t connected yet. Check the Porch menu on both devices.", machine_label(name)), false);
                        }
                        PairState::Expired => self.result(
                            "Code expired",
                            "Codes work once and expire after five minutes.",
                            true,
                        ),
                        PairState::Replaced => self.result(
                            "Code replaced",
                            "Use the new code shown elsewhere on this Mac.",
                            false,
                        ),
                        _ => {
                            let detail = match report.reason.as_deref() {
                                Some("too_many_failures") => "Too many incorrect attempts. Show a new code to try again.",
                                Some("host_full") => "Unpair an unused device in the Porch menu first.",
                                Some("already_paired") => "Another device has the same identity. Check your paired devices before retrying.",
                                _ => "This code no longer works.",
                            };
                            self.result("Code cancelled", detail, true);
                        }
                    }
                }
                Event::Joined(_) | Event::Error(_)
                    if matches!(self.page, Page::Joining) && self.closing =>
                {
                    let _ = commands.send(Action::Refresh);
                    self.window.close();
                    return true;
                }
                Event::Error(message) => {
                    self.stop = None;
                    self.worker = None;
                    self.closing = false;
                    if matches!(self.page, Page::Joining) {
                        self.form(&message);
                    } else {
                        self.result("Pairing interrupted", &message, true);
                    }
                }
                _ if self.closing => {}
                Event::Nearby(candidates) if matches!(self.page, Page::Form) => {
                    self.form.suggestions(candidates)
                }
                Event::Edited if matches!(self.page, Page::Form) => {
                    self.form.message("");
                    self.form
                        .pair
                        .setEnabled(self.target.ivars().digits.code().is_some());
                }
                Event::Pair if matches!(self.page, Page::Form) => self.start_join(),
                Event::Joined(Join::Paired { machine }) => self.paired(&machine.name, commands),
                Event::Joined(Join::Failed { error }) => {
                    if error.code == "multiple_hosts" {
                        self.form.manual(false);
                        self.form.suggestions(error.candidates);
                    } else if matches!(error.code.as_str(), "no_host" | "unreachable") {
                        self.form.suggestions(vec![]);
                        self.form.manual(true);
                    }
                    self.form(&error.message);
                }
                Event::Show if matches!(self.page, Page::Result) => self.start_host(),
                Event::Shown(shown) => self.invitation(shown),
                Event::Progress(report) => match &self.page {
                    Page::Showing(_) if report.state == PairState::Accepted => {
                        self.page = Page::Busy;
                        self.busy("Finishing pairing…");
                    }
                    Page::Showing(invite) => {
                        invite.countdown(report.expires_in.unwrap_or_default())
                    }
                    _ => {}
                },
                Event::Address => match &mut self.page {
                    Page::Showing(invite) => invite.toggle_details(),
                    Page::Form => {
                        let manual = self.form.address.isHidden();
                        self.form.manual(manual);
                        self.form.message("");
                        if manual {
                            self.window.makeFirstResponder(Some(&self.form.address));
                        } else {
                            self.target.ivars().digits.focus(0);
                        }
                    }
                    _ => {}
                },
                Event::Copy => {
                    let Page::Showing(invite) = &self.page else {
                        continue;
                    };
                    let (text, done) = if invite.expanded {
                        (format!("porch pair {}", invite.code), "Command copied")
                    } else {
                        (invite.code.clone(), "Code copied")
                    };
                    let clipboard = NSPasteboard::generalPasteboard();
                    clipboard.clearContents();
                    let ok =
                        clipboard.setString_forType(&s(&text), unsafe { NSPasteboardTypeString });
                    invite
                        .copy
                        .setTitle(&s(if ok { done } else { "Clipboard unavailable" }));
                }
                _ => {}
            }
        }
        false
    }
    /// The process is about to exit. Let the CLI invalidate a live code first.
    pub fn shutdown(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn confirm_unpair(name: &str) -> bool {
    let mtm = MainThreadMarker::new().unwrap();
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&s(&format!("Unpair {name}?")));
    alert.setInformativeText(&s(
        "You’ll need a new code to open each other’s apps again.",
    ));
    alert.addButtonWithTitle(&s("Cancel"));
    alert.addButtonWithTitle(&s("Unpair"));
    alert.runModal() == NSAlertSecondButtonReturn
}

pub fn unpair_warning(name: &str, result: Result<Vec<u8>, String>) -> Option<(String, String)> {
    let out = match result {
        Err(e) => return Some((format!("Couldn’t unpair {name}"), e)),
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
    };
    if out["access_revoked"] != true {
        return Some((format!("Couldn’t confirm that {name} lost access"),
            "For older pairings, run porch discovery revoke to revoke all devices’ access. Pair the devices you trust again.".into()));
    }
    if out["reached"] != true {
        return Some((
            format!("Unpaired {name} on this Mac"),
            "The other device was unreachable. Unpair this Mac there too.".into(),
        ));
    }
    None
}
