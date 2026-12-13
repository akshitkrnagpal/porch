//! Six native fields. Handle edits synchronously so the next keystroke
//! reaches the next field even before the menu's event loop wakes.
use super::{frame, s, session, wire, Target};
use objc2::{rc::Retained, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSControl, NSFont, NSTextAlignment, NSTextField, NSView,
};
use std::cell::Cell;

const COUNT: usize = 6;
type Code = [u8; COUNT];

pub(super) struct Digits {
    fields: [Retained<NSTextField>; COUNT],
    // ASCII digits, with a zero byte for each unfilled slot.
    value: Cell<Code>,
}

impl Digits {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let fields = std::array::from_fn(|i| {
            let x = 42. + 46. * i as f64 + if i >= 3 { 14. } else { 0. };
            let field =
                NSTextField::initWithFrame(NSTextField::alloc(mtm), frame(x, 20., 38., 38.));
            field.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
            field.setAlignment(NSTextAlignment::Center);
            field.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(25., 0.2)));
            field.setUsesSingleLineMode(true);
            let label = s(&format!("Pairing code, digit {} of {COUNT}", i + 1));
            let _: () = unsafe { objc2::msg_send![&*field, setAccessibilityLabel: &*label] };
            field
        });
        Self {
            fields,
            value: Cell::new([0; COUNT]),
        }
    }

    pub fn install(&self, view: &NSView, target: &Target) {
        for field in &self.fields {
            wire(field, target);
            view.addSubview(field);
        }
    }

    pub fn index(&self, control: &NSControl) -> Option<usize> {
        self.fields
            .iter()
            .position(|f| std::ptr::eq::<NSControl>(&***f, control))
    }

    pub fn code(&self) -> Option<String> {
        let digits = self.value.get();
        digits
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| digits.into_iter().map(char::from).collect())
    }

    pub fn focus(&self, index: usize) {
        if let Some(field) = self.fields.get(index) {
            unsafe { field.selectText(None) };
        }
    }

    fn set(&self, index: usize, digit: u8) {
        let mut value = self.value.get();
        value[index] = digit;
        self.value.set(value);
        let field = &self.fields[index];
        let text = s(char::from(digit).to_string().trim_end_matches('\0'));
        if let Some(editor) = field.currentEditor() {
            editor.setString(&text);
        } else {
            field.setStringValue(&text);
        }
    }

    pub fn backspace(&self, index: usize) {
        // An empty slot clears the one before it.
        let i = index - usize::from(index > 0 && self.value.get()[index] == 0);
        self.set(i, 0);
        self.focus(i);
    }

    pub fn edit(&self, index: usize) {
        let field = &self.fields[index];
        let text = field
            .currentEditor()
            .map_or_else(|| field.stringValue(), |editor| editor.string())
            .to_string();
        match text.as_bytes() {
            [] => self.set(index, 0),
            [digit @ b'0'..=b'9'] => {
                self.set(index, *digit);
                self.focus(index + 1);
            }
            _ => {
                // A complete pasted code replaces all six slots from any
                // position. Reject malformed pastes instead of truncating.
                if let Ok(code) = session::code(&text) {
                    for (i, digit) in code.bytes().enumerate() {
                        self.set(i, digit);
                    }
                    self.focus(COUNT - 1);
                } else {
                    self.set(index, self.value.get()[index]);
                    self.focus(index);
                }
            }
        }
    }
}
