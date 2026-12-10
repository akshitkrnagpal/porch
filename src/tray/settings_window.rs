//! The macOS Settings window: launch at login, update checks, and links.
//! Its controls report to the menu through a channel and a waker, like menu
//! clicks; the menu owns every setting and redraws the window from it.
use super::prefs::UpdateStatus;
use super::Waker;
use objc2::{
    define_class, msg_send, rc::Retained, runtime::AnyObject, sel, DefinedClass as _,
    MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSAlert, NSApplication, NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSControlSize,
    NSControlStateValueOff, NSControlStateValueOn, NSFont, NSImage, NSImageView, NSLineBreakMode,
    NSProgressIndicator, NSProgressIndicatorStyle, NSResponder, NSSwitch, NSTextAlignment,
    NSTextField, NSTitlePosition, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString};
use std::sync::mpsc::Sender;

/// What the window asks the menu to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    LaunchAtLogin(bool),
    CheckAutomatically(bool),
    /// The update row's button: check, install or restart, by its state.
    UpdateButton,
}

/// What the window shows.
pub struct View<'a> {
    pub login: bool,
    pub check_updates: bool,
    pub update: &'a UpdateStatus,
}

const WIDTH: f64 = 460.0;
const MARGIN: f64 = 20.0;
const PAD: f64 = 14.0;
const ROW: f64 = 44.0;
const LINKS: [(&str, &str, &str, &str); 4] = [
    (
        "chevron.left.forwardslash.chevron.right",
        "GitHub",
        "akshitkrnagpal/porch",
        "https://github.com/akshitkrnagpal/porch",
    ),
    (
        "book",
        "Documentation",
        "akshitkrnagpal.github.io/porch",
        "https://akshitkrnagpal.github.io/porch/",
    ),
    ("", "X", "@akshit_io", "https://x.com/akshit_io"),
    (
        "envelope",
        "Email",
        "hello@akshit.io",
        "mailto:hello@akshit.io",
    ),
];

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

pub struct TargetIvars {
    events: Sender<Event>,
    wake: Waker,
}

define_class!(
    /// Receives the window's control actions.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PorchSettingsTarget"]
    #[ivars = TargetIvars]
    struct Target;

    impl Target {
        #[unsafe(method(loginChanged:))]
        fn login_changed(&self, sender: &NSSwitch) {
            self.send(Event::LaunchAtLogin(sender.state() == NSControlStateValueOn));
        }
        #[unsafe(method(autoChanged:))]
        fn auto_changed(&self, sender: &NSSwitch) {
            self.send(Event::CheckAutomatically(sender.state() == NSControlStateValueOn));
        }
        #[unsafe(method(updateClicked:))]
        fn update_clicked(&self, _sender: &AnyObject) {
            self.send(Event::UpdateButton);
        }
        #[unsafe(method(linkClicked:))]
        fn link_clicked(&self, sender: &NSButton) {
            if let Some((_, _, _, url)) = usize::try_from(sender.tag())
                .ok()
                .and_then(|i| LINKS.get(i))
            {
                // `open` hands it to the browser or mail app; nothing to wait for.
                let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
            }
        }
    }
);
impl Target {
    fn new(mtm: MainThreadMarker, events: Sender<Event>, wake: Waker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars { events, wake });
        unsafe { msg_send![super(this), init] }
    }
    fn send(&self, event: Event) {
        let ivars = self.ivars();
        if ivars.events.send(event).is_ok() {
            (ivars.wake)();
        }
    }
}

define_class!(
    /// A content view laid out from the top, as the window reads.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PorchFlippedView"]
    struct Flipped;

    impl Flipped {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

pub struct SettingsWindow {
    window: Retained<NSWindow>,
    login: Retained<NSSwitch>,
    auto: Retained<NSSwitch>,
    status: Retained<NSTextField>,
    button: Retained<NSButton>,
    spinner: Retained<NSProgressIndicator>,
    /// The top of the update row, which `update` lays out.
    update_top: f64,
    _target: Retained<Target>,
}

fn label(text: &str, font: &NSFont, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    label.setFont(Some(font));
    label.sizeToFit();
    label
}
/// `view` at `x`, vertically centred in the row starting at `y`.
fn place(view: &NSView, x: f64, y: f64) {
    let height = view.frame().size.height;
    view.setFrameOrigin(NSPoint::new(x, (y + (ROW - height) / 2.0).round()));
}
fn switch(
    on: bool,
    target: &Target,
    action: objc2::runtime::Sel,
    mtm: MainThreadMarker,
) -> Retained<NSSwitch> {
    let switch = NSSwitch::new(mtm);
    switch.setControlSize(NSControlSize::Regular);
    switch.sizeToFit();
    switch.setState(if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    unsafe {
        switch.setTarget(Some(target));
        switch.setAction(Some(action));
    }
    switch
}

impl SettingsWindow {
    pub fn new(events: Sender<Event>, wake: Waker, view: &View) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let target = Target::new(mtm, events, wake);
        let content: Retained<Flipped> = unsafe { msg_send![Flipped::alloc(mtm), init] };
        let add = |view: &NSView| content.addSubview(view);
        let inner = WIDTH - 2.0 * MARGIN;
        let right = WIDTH - MARGIN - PAD;
        let body = NSFont::systemFontOfSize(NSFont::systemFontSize());
        let small = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
        let secondary = NSColor::secondaryLabelColor();

        // Name and version, centred.
        let mut y = 22.0;
        let title = label(
            "porch",
            &NSFont::monospacedSystemFontOfSize_weight(30.0, 0.0),
            mtm,
        );
        title.setFrame(rect(MARGIN, y, inner, title.frame().size.height));
        title.setAlignment(NSTextAlignment::Center);
        add(&title);
        y += title.frame().size.height + 4.0;
        let subtitle = label(
            &format!(
                "Stable named URLs for local dev servers · Version {}",
                env!("CARGO_PKG_VERSION")
            ),
            &body,
            mtm,
        );
        subtitle.setTextColor(Some(&secondary));
        subtitle.setFrame(rect(MARGIN, y, inner, subtitle.frame().size.height));
        subtitle.setAlignment(NSTextAlignment::Center);
        add(&subtitle);
        y += subtitle.frame().size.height + 20.0;

        // A section heading and the rounded group under it, `rows` tall.
        let section = |y: &mut f64, heading: &str, rows: usize| -> f64 {
            let heading = label(
                heading,
                &NSFont::boldSystemFontOfSize(NSFont::systemFontSize()),
                mtm,
            );
            heading.setFrameOrigin(NSPoint::new(MARGIN + 4.0, *y));
            add(&heading);
            *y += heading.frame().size.height + 6.0;
            let group = NSBox::initWithFrame(
                NSBox::alloc(mtm),
                rect(MARGIN, *y, inner, ROW * rows as f64),
            );
            group.setBoxType(NSBoxType::Custom);
            group.setTitlePosition(NSTitlePosition::NoTitle);
            group.setBorderWidth(0.0);
            group.setCornerRadius(10.0);
            group.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.05));
            add(&group);
            for row in 1..rows {
                let line = NSBox::initWithFrame(
                    NSBox::alloc(mtm),
                    rect(MARGIN + PAD, *y + ROW * row as f64, inner - 2.0 * PAD, 1.0),
                );
                line.setBoxType(NSBoxType::Separator);
                add(&line);
            }
            let top = *y;
            *y += ROW * rows as f64 + 18.0;
            top
        };

        // General
        let top = section(&mut y, "General", 1);
        let text = label("Launch at Login", &body, mtm);
        place(&text, MARGIN + PAD, top);
        add(&text);
        let login = switch(view.login, &target, sel!(loginChanged:), mtm);
        place(&login, right - login.frame().size.width, top);
        add(&login);

        // Updates
        let top = section(&mut y, "Updates", 2);
        let text = label("Automatically check for updates", &body, mtm);
        place(&text, MARGIN + PAD, top);
        add(&text);
        let auto = switch(view.check_updates, &target, sel!(autoChanged:), mtm);
        place(&auto, right - auto.frame().size.width, top);
        add(&auto);
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Check for Updates…"),
                Some(&target),
                Some(sel!(updateClicked:)),
                mtm,
            )
        };
        add(&button);
        let spinner = NSProgressIndicator::new(mtm);
        spinner.setStyle(NSProgressIndicatorStyle::Spinning);
        spinner.setControlSize(NSControlSize::Small);
        spinner.setDisplayedWhenStopped(false);
        spinner.sizeToFit();
        add(&spinner);
        let status = label("", &body, mtm);
        status.setTextColor(Some(&secondary));
        status.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        add(&status);
        // Laid out by `update`, since the button's title changes.
        let update_top = top + ROW;

        // Links
        let top = section(&mut y, "Links", LINKS.len());
        for (index, (symbol, name, detail, _)) in LINKS.iter().enumerate() {
            let row = top + ROW * index as f64;
            let icon: Retained<NSView> = if symbol.is_empty() {
                // No SF Symbol for X's mark; the letter stands in.
                let x = label("𝕏", &NSFont::systemFontOfSize(17.0), mtm);
                Retained::into_super(Retained::into_super(x))
            } else {
                match NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str(symbol),
                    None,
                ) {
                    Some(image) => {
                        let view = NSImageView::imageViewWithImage(&image, mtm);
                        view.setContentTintColor(Some(&NSColor::labelColor()));
                        Retained::into_super(Retained::into_super(view))
                    }
                    None => label("", &body, mtm).into_super().into_super(),
                }
            };
            let icon_width = icon.frame().size.width;
            place(
                &icon,
                (MARGIN + PAD + (20.0 - icon_width) / 2.0).round(),
                row,
            );
            add(&icon);
            let text = label(name, &body, mtm);
            place(&text, MARGIN + PAD + 30.0, row);
            add(&text);
            let mut x = right;
            if let Some(arrow) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str("arrow.up.right"),
                None,
            ) {
                let arrow = NSImageView::imageViewWithImage(&arrow, mtm);
                arrow.setContentTintColor(Some(&secondary));
                x -= arrow.frame().size.width;
                place(&arrow, x, row);
                add(&arrow);
                x -= 10.0;
            }
            let detail = label(detail, &body, mtm);
            detail.setTextColor(Some(&secondary));
            place(&detail, x - detail.frame().size.width, row);
            add(&detail);
            // A clear button over the whole row takes the click.
            let hit = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(""),
                    Some(&target),
                    Some(sel!(linkClicked:)),
                    mtm,
                )
            };
            hit.setTransparent(true);
            hit.setTag(index as isize);
            hit.setFrame(rect(MARGIN, row, inner, ROW));
            hit.setToolTip(Some(&NSString::from_str(LINKS[index].3)));
            add(&hit);
        }

        let footer = label("Open source under the MIT License", &small, mtm);
        footer.setTextColor(Some(&NSColor::tertiaryLabelColor()));
        footer.setFrame(rect(MARGIN, y - 4.0, inner, footer.frame().size.height));
        footer.setAlignment(NSTextAlignment::Center);
        add(&footer);
        let height = y - 4.0 + footer.frame().size.height + 20.0;

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, WIDTH, height),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // Kept and reopened by the menu, never freed by AppKit on close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("Porch Settings"));
        window.setContentView(Some(&content));
        window.center();
        let settings = Self {
            window,
            login,
            auto,
            status,
            button,
            spinner,
            update_top,
            _target: target,
        };
        settings.update(view);
        Some(settings)
    }

    /// Bring the window forward, over other apps: the menu is an accessory
    /// app, so it is never active on its own.
    pub fn show(&self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        self.window.makeKeyAndOrderFront(None);
        // No focus ring on the first switch: nothing here takes typing.
        self.window.makeFirstResponder(None);
    }

    pub fn is_visible(&self) -> bool {
        self.window.isVisible()
    }

    pub fn update(&self, view: &View) {
        let state = |on| {
            if on {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            }
        };
        if self.login.state() != state(view.login) {
            self.login.setState(state(view.login));
        }
        if self.auto.state() != state(view.check_updates) {
            self.auto.setState(state(view.check_updates));
        }
        let (text, button, enabled) = update_row(view.update);
        let busy = view.update.busy();
        self.button.setTitle(&NSString::from_str(button));
        self.button.setEnabled(enabled);
        self.button.sizeToFit();
        let row = self.update_top;
        let button_width = self.button.frame().size.width;
        let button_x = WIDTH - MARGIN - PAD - button_width + 6.0;
        place(&self.button, button_x, row);
        let spinner_width = self.spinner.frame().size.width;
        let spinner_x = button_x - 6.0 - spinner_width;
        place(&self.spinner, spinner_x, row);
        unsafe {
            if busy {
                self.spinner.startAnimation(None);
            } else {
                self.spinner.stopAnimation(None);
            }
        }
        self.status.setStringValue(&NSString::from_str(&text));
        self.status.setToolTip(Some(&NSString::from_str(&text)));
        self.status.sizeToFit();
        let width = (spinner_x - 8.0 - (MARGIN + PAD)).min(self.status.frame().size.width);
        self.status
            .setFrameSize(NSSize::new(width, self.status.frame().size.height));
        place(&self.status, MARGIN + PAD, row);
    }
}

/// The update row's status text, button title, and whether the button works.
pub fn update_row(status: &UpdateStatus) -> (String, &'static str, bool) {
    let current = env!("CARGO_PKG_VERSION");
    match status {
        UpdateStatus::Unknown => (format!("Porch {current}"), "Check for Updates…", true),
        UpdateStatus::Checking => ("Checking for updates…".into(), "Check for Updates…", false),
        UpdateStatus::UpToDate => (
            format!("Porch {current} is up to date"),
            "Check for Updates…",
            true,
        ),
        UpdateStatus::Available(v) => (format!("Porch {v} is available"), "Update Now", true),
        UpdateStatus::Installing(v) => (format!("Installing Porch {v}…"), "Update Now", false),
        UpdateStatus::Installed(v) => (format!("Porch {v} is installed"), "Restart Menu", true),
        UpdateStatus::Failed(error) => (error.clone(), "Try Again", true),
    }
}

/// Tell the user something went wrong, over the settings window.
pub fn alert(message: &str, detail: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.setInformativeText(&NSString::from_str(detail));
    alert.runModal();
}
