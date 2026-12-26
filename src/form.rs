//! The login form for clients without NLA. It is only a picture, so it needs no desktop.

#![allow(
    unsafe_code,
    reason = "text and keyboard layouts are only reachable through FFI"
)]

use ironrdp_server::Credentials;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
    DrawTextW, FillRect, GdiFlush, HDC, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HKL, KLF_NOTELLSHELL, LoadKeyboardLayoutW, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, ToUnicodeEx,
    VK_BACK, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL,
    VK_RETURN, VK_RMENU, VK_RSHIFT, VK_SHIFT, VK_TAB,
};
use windows::core::{Error, HSTRING, Result, w};

use crate::capture::{BYTES_PER_PIXEL, Frame};
use crate::input::{Action, Held};

/// Longer than any name or password that Windows accepts.
const FIELD_LIMIT: usize = 256;
const SHIFTED: i32 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    User,
    Password,
}

/// What an action means for the caller.
pub enum Step {
    Nothing,
    /// The picture is not up to date any more.
    Changed,
    Submit(Credentials),
}

pub struct Form {
    user: String,
    password: String,
    focus: Focus,
    pub message: &'static str,
    /// The first half of a character that needs two UTF-16 units.
    half: Option<u16>,
    pointer: (i32, i32),
    size: (u32, u32),
    keyboard: Keyboard,
}

impl Form {
    pub fn new(user: String, layout: u32, size: (u32, u32)) -> Self {
        Self {
            focus: if user.is_empty() {
                Focus::User
            } else {
                Focus::Password
            },
            user,
            password: String::new(),
            message: "",
            half: None,
            pointer: (0, 0),
            size,
            keyboard: Keyboard::new(layout),
        }
    }

    pub fn failed(&mut self) {
        self.password.clear();
        self.focus = Focus::Password;
        // Does not tell which of them it was.
        self.message = "Wrong user name or password, or no permission to connect.";
    }

    pub fn apply(&mut self, action: Action) -> Step {
        match action {
            Action::MoveTo(x, y) => {
                let scale =
                    |value: i32, length: u32| (i64::from(value) * i64::from(length) / 65536) as i32;
                self.pointer = (scale(x, self.size.0), scale(y, self.size.1));
                Step::Nothing
            }
            Action::Down(Held::Left) => self.click(),
            Action::Down(Held::Key { code, extended }) => {
                let (key, text) = self.keyboard.press(code, extended);
                if key == VK_RETURN.0 {
                    self.submit()
                } else if key == VK_TAB.0 {
                    self.focus = match self.focus {
                        Focus::User => Focus::Password,
                        Focus::Password => Focus::User,
                    };
                    Step::Changed
                } else if key == VK_BACK.0 {
                    self.field().pop();
                    Step::Changed
                } else {
                    self.insert(&text)
                }
            }
            Action::Up(Held::Key { code, extended }) => {
                self.keyboard.release(code, extended);
                Step::Nothing
            }
            Action::Down(Held::Unicode(unit)) => {
                let units: Vec<_> = self.half.take().into_iter().chain([unit]).collect();
                match String::from_utf16(&units) {
                    Ok(text) => self.insert(&text),
                    Err(_) => {
                        self.half = Some(unit);
                        Step::Nothing
                    }
                }
            }
            _ => Step::Nothing,
        }
    }

    fn field(&mut self) -> &mut String {
        match self.focus {
            Focus::User => &mut self.user,
            Focus::Password => &mut self.password,
        }
    }

    fn insert(&mut self, text: &str) -> Step {
        let field = self.field();
        for character in text.chars().filter(|character| !character.is_control()) {
            if field.chars().count() < FIELD_LIMIT {
                field.push(character);
            }
        }
        Step::Changed
    }

    fn click(&mut self) -> Step {
        let places = Places::new(self.size);
        let (x, y) = self.pointer;
        let hit = |place: &RECT| {
            (place.left..place.right).contains(&x) && (place.top..place.bottom).contains(&y)
        };
        if hit(&places.user) {
            self.focus = Focus::User;
        } else if hit(&places.password) {
            self.focus = Focus::Password;
        } else if hit(&places.button) {
            return self.submit();
        }
        Step::Changed
    }

    fn submit(&mut self) -> Step {
        if self.user.is_empty() {
            self.focus = Focus::User;
            return Step::Changed;
        }
        if self.password.is_empty() {
            self.focus = Focus::Password;
            return Step::Changed;
        }
        self.message = "Logging in...";
        let (domain, username) = match self.user.split_once('\\') {
            Some((domain, username)) => (Some(domain.to_owned()), username.to_owned()),
            None => (None, self.user.clone()),
        };
        Step::Submit(Credentials {
            username,
            password: std::mem::take(&mut self.password),
            domain,
        })
    }

    pub fn draw(&self) -> Result<Frame> {
        let canvas = Canvas::new(self.size)?;
        let places = Places::new(self.size);
        let (width, height) = (self.size.0 as i32, self.size.1 as i32);
        const BLUE: u32 = 0x5A_3A_1E;
        const WHITE: u32 = 0xFF_FF_FF;
        const GRAY: u32 = 0xC0_C0_C0;
        const BLACK: u32 = 0;
        canvas.fill(area(0, 0, width, height), BLUE)?;
        canvas.text(places.title, "WinRDPd", 34, WHITE, true)?;
        let hidden = "\u{25CF}".repeat(self.password.chars().count());
        for (place, label, text, focus) in [
            (places.user, "User", &self.user, Focus::User),
            (places.password, "Password", &hidden, Focus::Password),
        ] {
            let has_focus = self.focus == focus;
            let label_place = area(place.left, place.top - 26, place.right, place.top);
            canvas.text(label_place, label, 18, WHITE, false)?;
            canvas.fill(place, if has_focus { WHITE } else { GRAY })?;
            let inside = area(place.left + 8, place.top, place.right - 8, place.bottom);
            let cursor = if has_focus { "|" } else { "" };
            canvas.text(inside, &format!("{text}{cursor}"), 20, BLACK, false)?;
        }
        canvas.fill(places.button, 0xD0_80_30)?;
        canvas.text(places.button, "Log in", 20, WHITE, true)?;
        canvas.text(places.message, self.message, 18, WHITE, true)?;
        canvas.finish()
    }
}

struct Places {
    title: RECT,
    user: RECT,
    password: RECT,
    button: RECT,
    message: RECT,
}

impl Places {
    fn new((width, height): (u32, u32)) -> Self {
        let left = (width as i32 - 360) / 2;
        let top = (height as i32 - 340) / 2;
        let row = |from: i32, to: i32| area(left, top + from, left + 360, top + to);
        Self {
            title: row(0, 50),
            user: row(90, 126),
            password: row(166, 202),
            button: row(226, 264),
            message: area(0, top + 284, width as i32, top + 314),
        }
    }
}

fn area(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

/// A picture in memory that GDI can draw on.
struct Canvas {
    context: HDC,
    bitmap: HGDIOBJ,
    previous: HGDIOBJ,
    pixels: *const u8,
    size: (u32, u32),
}

impl Canvas {
    fn new(size: (u32, u32)) -> Result<Self> {
        let format = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0 as i32,
                // Negative means that the first row is the top one.
                biHeight: -(size.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: the format is a live local that describes itself, and the out pointer is one too.
        // The new context is deleted if there is no bitmap, and otherwise when the canvas is dropped.
        unsafe {
            let context = CreateCompatibleDC(None);
            if context.is_invalid() {
                return Err(Error::from_thread());
            }
            let bitmap = CreateDIBSection(None, &format, DIB_RGB_COLORS, &mut pixels, None, 0)
                .inspect_err(|_| {
                    let _ = DeleteDC(context);
                })?;
            let previous = SelectObject(context, bitmap.into());
            SetBkMode(context, TRANSPARENT);
            Ok(Self {
                context,
                bitmap: bitmap.into(),
                previous,
                pixels: pixels.cast(),
                size,
            })
        }
    }

    /// Colors are blue, green and red, from the highest byte down.
    fn fill(&self, place: RECT, color: u32) -> Result<()> {
        // SAFETY: the context is live, and the brush is deleted after its only use.
        unsafe {
            let brush = CreateSolidBrush(COLORREF(color));
            let result = FillRect(self.context, &place, brush);
            let _ = DeleteObject(brush.into());
            if result == 0 {
                return Err(Error::from_thread());
            }
        }
        Ok(())
    }

    fn text(&self, place: RECT, text: &str, size: i32, color: u32, centered: bool) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let mut units: Vec<u16> = text.encode_utf16().collect();
        let mut place = place;
        let alignment = if centered { DT_CENTER } else { DT_LEFT };
        // SAFETY: the context is live, and the buffer and the rectangle are live locals. The font is
        // deselected before it is deleted. Without this font Windows chooses a similar one.
        let height = unsafe {
            let font = CreateFontW(
                -size,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let previous = SelectObject(self.context, font.into());
            SetTextColor(self.context, COLORREF(color));
            let height = DrawTextW(
                self.context,
                &mut units,
                &mut place,
                alignment | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SelectObject(self.context, previous);
            let _ = DeleteObject(font.into());
            height
        };
        if height == 0 {
            return Err(Error::from_thread());
        }
        Ok(())
    }

    fn finish(self) -> Result<Frame> {
        let (width, height) = self.size;
        let length = width as usize * height as usize * BYTES_PER_PIXEL;
        // SAFETY: the bitmap has this many bytes, because rows of 32 bit pixels need no padding, and
        // it lives as long as the canvas. GDI finished drawing.
        let pixels = unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.pixels, length).to_vec()
        };
        Ok(Frame {
            width,
            height,
            pixels,
        })
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: the handles are live and have no other owner. The bitmap is deselected first.
        unsafe {
            SelectObject(self.context, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.context);
        }
    }
}

/// Turns keys into text with the keyboard layout of the client.
struct Keyboard {
    /// A handle, kept as a number so that the form can move between threads.
    layout: isize,
    /// The highest bit of each key means down, the lowest one means turned on.
    state: [u8; 256],
}

impl Keyboard {
    fn new(layout: u32) -> Self {
        let name = HSTRING::from(format!("{layout:08X}"));
        // SAFETY: the name is terminated. For an unknown layout Windows returns the default one or
        // an error. Without a handle it uses the layout of the thread.
        let layout = unsafe { LoadKeyboardLayoutW(&name, KLF_NOTELLSHELL) };
        Self {
            layout: layout.map_or(0, |layout| layout.0 as isize),
            state: [0; 256],
        }
    }

    fn key(&self, code: u8, extended: bool) -> u16 {
        let code = u32::from(code) | if extended { 0xE000 } else { 0 };
        let layout = HKL(self.layout as *mut _);
        // SAFETY: the function accepts any value.
        unsafe { MapVirtualKeyExW(code, MAPVK_VSC_TO_VK_EX, Some(layout)) as u16 }
    }

    /// Returns the virtual key and the text it writes.
    fn press(&mut self, code: u8, extended: bool) -> (u16, String) {
        // The client does not say whether Num Lock is on. Digits are what a login needs.
        const KEYPAD: &[u8; 13] = b"789-456+1230.";
        if !extended
            && let Some(digit) = code
                .checked_sub(0x47)
                .and_then(|at| KEYPAD.get(usize::from(at)))
        {
            return (0, char::from(*digit).to_string());
        }
        let key = self.key(code, extended);
        if key == VK_CAPITAL.0 {
            self.state[usize::from(key)] ^= 1;
        }
        self.set(key, true);
        let mut text = [0_u16; 8];
        // SAFETY: the state has the required 256 bytes and the buffer is a live local.
        let length = unsafe {
            ToUnicodeEx(
                key.into(),
                code.into(),
                &self.state,
                &mut text,
                0,
                Some(HKL(self.layout as *mut _)),
            )
        };
        // Negative for an accent that waits for its letter. Windows adds it to the next key.
        let length = usize::try_from(length).unwrap_or(0).min(text.len());
        (key, String::from_utf16_lossy(&text[..length]))
    }

    fn release(&mut self, code: u8, extended: bool) {
        let key = self.key(code, extended);
        self.set(key, false);
    }

    fn set(&mut self, key: u16, down: bool) {
        let mut set = |key: u16| {
            if let Some(state) = self.state.get_mut(usize::from(key)) {
                *state = *state & 1 | if down { SHIFTED as u8 } else { 0 };
            }
        };
        set(key);
        // Layouts look only at the key without a side.
        if [VK_LSHIFT.0, VK_RSHIFT.0].contains(&key) {
            set(VK_SHIFT.0);
        } else if [VK_LCONTROL.0, VK_RCONTROL.0].contains(&key) {
            set(VK_CONTROL.0);
        } else if key == VK_LMENU.0 {
            set(VK_MENU.0);
        } else if key == VK_RMENU.0 {
            // AltGr counts as both.
            set(VK_MENU.0);
            set(VK_CONTROL.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITALIAN: u32 = 0x0410;
    const SIZE: (u32, u32) = (800, 600);

    fn key(code: u8) -> Held {
        Held::Key {
            code,
            extended: false,
        }
    }

    fn tap(form: &mut Form, code: u8) -> Step {
        let step = form.apply(Action::Down(key(code)));
        form.apply(Action::Up(key(code)));
        step
    }

    #[test]
    fn keys_follow_the_layout_of_the_client() {
        let mut form = Form::new(String::new(), ITALIAN, SIZE);
        // a, è, Shift + è, AltGr + ò, and 7 on the keypad.
        tap(&mut form, 0x1E);
        tap(&mut form, 0x1A);
        form.apply(Action::Down(key(0x2A)));
        tap(&mut form, 0x1A);
        form.apply(Action::Up(key(0x2A)));
        let alt = Held::Key {
            code: 0x38,
            extended: true,
        };
        form.apply(Action::Down(alt));
        tap(&mut form, 0x27);
        form.apply(Action::Up(alt));
        tap(&mut form, 0x47);
        assert_eq!(form.user, "aèé@7");
        // Backspace, then Caps Lock and a.
        for code in [0x0E, 0x3A, 0x1E] {
            tap(&mut form, code);
        }
        assert_eq!(form.user, "aèé@A");
    }

    #[test]
    fn form_submits_only_complete_credentials() {
        let mut form = Form::new("PC\\anna".to_owned(), ITALIAN, SIZE);
        assert!(matches!(tap(&mut form, 0x1C), Step::Changed));
        // One character in two units.
        for unit in "p😀".encode_utf16() {
            form.apply(Action::Down(Held::Unicode(unit)));
        }
        let Step::Submit(credentials) = tap(&mut form, 0x1C) else {
            panic!("not submitted")
        };
        assert_eq!(credentials.username, "anna");
        assert_eq!(credentials.domain.as_deref(), Some("PC"));
        assert_eq!(credentials.password, "p😀");
        assert!(form.password.is_empty());
    }

    #[test]
    fn mouse_chooses_fields_and_fields_have_a_limit() {
        let mut form = Form::new("anna".to_owned(), ITALIAN, SIZE);
        let places = Places::new(SIZE);
        let click = |form: &mut Form, place: RECT| {
            let scale = |at: i32, length: u32| (at * 65536 + 32768) / length as i32;
            form.apply(Action::MoveTo(
                scale(place.left + 1, SIZE.0),
                scale(place.top + 1, SIZE.1),
            ));
            form.apply(Action::Down(Held::Left))
        };
        click(&mut form, places.user);
        for _ in 0..2 * FIELD_LIMIT {
            tap(&mut form, 0x1E);
        }
        assert_eq!(form.user.chars().count(), FIELD_LIMIT);
        click(&mut form, places.password);
        tap(&mut form, 0x1E);
        assert_eq!(form.password, "a");
        assert!(matches!(click(&mut form, places.button), Step::Submit(_)));
    }

    #[test]
    fn picture_shows_changes_but_not_the_password() {
        let mut form = Form::new("anna".to_owned(), ITALIAN, SIZE);
        let empty = form.draw().unwrap();
        assert_eq!((empty.width, empty.height), SIZE);
        assert_eq!(empty.pixels.len(), 800 * 600 * BYTES_PER_PIXEL);
        tap(&mut form, 0x1E);
        let one = form.draw().unwrap().pixels;
        assert!(one != empty.pixels);
        tap(&mut form, 0x0E);
        tap(&mut form, 0x30);
        assert!(form.draw().unwrap().pixels == one);
        // Smaller than the form, which is then cut off.
        assert!(Form::new(String::new(), 0, (100, 100)).draw().is_ok());
    }
}
