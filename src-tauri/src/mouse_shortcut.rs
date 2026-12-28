//! Mouse-button trigger for the global main-window shortcut.
//!
//! `tauri-plugin-global-shortcut` routes through `global-hotkey`, whose
//! `keyboard_types::Code` has no mouse variants, so a mouse trigger needs its
//! own low-level hook: `WH_MOUSE_LL` on Windows and a `CGEventTap` on macOS.
//! An unbound state passes every event through untouched.

use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, Mutex,
};

/// Mouse buttons that may trigger the main-window shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Middle,
    Back,
    Forward,
}

impl MouseButton {
    /// Persisted config token. Bare tokens only, never joined with modifiers.
    pub fn token(self) -> &'static str {
        match self {
            Self::Middle => "MouseMiddle",
            Self::Back => "MouseBack",
            Self::Forward => "MouseForward",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "mousemiddle" => Some(Self::Middle),
            "mouseback" => Some(Self::Back),
            "mouseforward" => Some(Self::Forward),
            _ => None,
        }
    }

    fn code(self) -> u32 {
        match self {
            Self::Middle => 1,
            Self::Back => 2,
            Self::Forward => 3,
        }
    }

    fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Middle),
            2 => Some(Self::Back),
            3 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// Hook state shared with the platform callbacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub binding: Option<MouseButton>,
    pub recording: bool,
}

impl State {
    fn encode(self) -> u32 {
        self.binding.map_or(0, MouseButton::code) | (u32::from(self.recording) << 3)
    }

    fn decode(bits: u32) -> Self {
        Self {
            binding: MouseButton::from_code(bits & 0b111),
            recording: bits & (1 << 3) != 0,
        }
    }
}

/// Lock-free state shared between the settings commands and the hook thread.
#[derive(Debug, Default)]
pub struct SharedState(AtomicU32);

impl SharedState {
    pub fn load(&self, order: Ordering) -> State {
        State::decode(self.0.load(order))
    }

    pub fn store(&self, state: State, order: Ordering) {
        self.0.store(state.encode(), order);
    }
}

/// What a single low-level mouse event should do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Drop the event so the foreground app never sees it.
    pub swallow: bool,
    /// Toggle the main window.
    pub trigger: bool,
    /// Deliver a recorded button to the settings recorder.
    pub record: Option<MouseButton>,
}

pub fn decide(state: &State, button: MouseButton, down: bool, injected: bool) -> Decision {
    if injected {
        // Synthetic input must never toggle the window or record a binding.
        return Decision::default();
    }
    if state.recording {
        // A recording session ends on the press that captured the button, so
        // the matching release is swallowed without recording it twice.
        return Decision {
            swallow: true,
            trigger: false,
            record: down.then_some(button),
        };
    }
    let bound = state.binding == Some(button);
    Decision {
        swallow: bound,
        trigger: bound && down,
        record: None,
    }
}

/// Maps a Windows low-level mouse message to a bindable button.
pub fn windows_button(message: u32, mouse_data: u32) -> Option<MouseButton> {
    const WM_MBUTTONDOWN: u32 = 0x0207;
    const WM_MBUTTONUP: u32 = 0x0208;
    const WM_XBUTTONDOWN: u32 = 0x020B;
    const WM_XBUTTONUP: u32 = 0x020C;
    const XBUTTON_MASK: u32 = 0xFFFF_0000;
    const XBUTTON1: u32 = 0x0001;
    const XBUTTON2: u32 = 0x0002;

    match message {
        WM_MBUTTONDOWN | WM_MBUTTONUP => Some(MouseButton::Middle),
        WM_XBUTTONDOWN | WM_XBUTTONUP => match (mouse_data & XBUTTON_MASK) >> 16 {
            XBUTTON1 => Some(MouseButton::Back),
            XBUTTON2 => Some(MouseButton::Forward),
            _ => None,
        },
        _ => None,
    }
}

/// Maps a macOS `kCGMouseEventButtonNumber` to a bindable button.
pub fn macos_button(number: i64) -> Option<MouseButton> {
    match number {
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Back),
        4 => Some(MouseButton::Forward),
        _ => None,
    }
}

/// How a macOS event tap callback must treat an incoming event type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacTapEvent {
    /// macOS disabled the tap; it reports no event and must be re-enabled
    /// before it can deliver mouse events again.
    Disabled,
    /// A bindable other-mouse press or release.
    Button { down: bool },
    /// An event this tap does not handle.
    Ignore,
}

/// Classifies a macOS event tap callback type. Secure input and slow callbacks
/// make macOS disable the tap, which arrives as a notification carrying no
/// event, so the callback must re-enable it instead of reading fields.
pub fn macos_tap_event(event_type: u32) -> MacTapEvent {
    const OTHER_MOUSE_DOWN: u32 = 25;
    const OTHER_MOUSE_UP: u32 = 26;
    const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    match event_type {
        TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT => MacTapEvent::Disabled,
        OTHER_MOUSE_DOWN => MacTapEvent::Button { down: true },
        OTHER_MOUSE_UP => MacTapEvent::Button { down: false },
        _ => MacTapEvent::Ignore,
    }
}

/// What the application must do for a hook event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// The bound button was pressed; toggle the main window.
    Toggle,
    /// The recorder captured this button.
    Recorded(MouseButton),
}

/// Applies [`decide`] to a stream of hook events and suppresses repeats.
pub struct Dispatcher {
    state: Arc<SharedState>,
    sink: Box<dyn FnMut(Dispatch) + Send>,
    held: Option<MouseButton>,
}

impl Dispatcher {
    pub fn new(state: Arc<SharedState>, sink: impl FnMut(Dispatch) + Send + 'static) -> Self {
        Self {
            state,
            sink: Box::new(sink),
            held: None,
        }
    }

    /// Returns whether the hook must drop the event.
    pub fn handle(&mut self, button: MouseButton, down: bool, injected: bool) -> bool {
        if injected {
            // Synthetic input must not toggle the window, record a binding or
            // disturb the real button state.
            return false;
        }
        let repeat = down && self.held == Some(button);
        if down {
            self.held = Some(button);
        } else if self.held == Some(button) {
            self.held = None;
        }
        let decision = decide(&self.state.load(Ordering::SeqCst), button, down, injected);
        if !repeat {
            if let Some(button) = decision.record {
                (self.sink)(Dispatch::Recorded(button));
            }
            if decision.trigger {
                (self.sink)(Dispatch::Toggle);
            }
        }
        decision.swallow
    }

    /// Forgets any half-tracked button. A disabled tap can miss a release, and
    /// a stale `held` would swallow the next genuine press.
    pub fn reset(&mut self) {
        self.held = None;
    }
}

/// Delivers a bound press or a recorded button to the application.
pub type Sink = Box<dyn FnMut(Dispatch) + Send>;

/// Owns the binding, the recording flag, the sink and the hook-thread claim.
pub struct Runtime {
    state: Arc<SharedState>,
    hook_running: Arc<AtomicBool>,
    sink: Arc<Mutex<Option<Sink>>>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            state: Arc::new(SharedState::default()),
            hook_running: Arc::new(AtomicBool::new(false)),
            sink: Arc::new(Mutex::new(None)),
        }
    }
}

impl Runtime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> Arc<SharedState> {
        Arc::clone(&self.state)
    }

    pub fn snapshot(&self) -> State {
        self.state.load(Ordering::SeqCst)
    }

    pub fn is_active(&self) -> bool {
        self.snapshot().binding.is_some()
    }

    pub fn set_binding(&self, binding: Option<MouseButton>) {
        let mut state = self.snapshot();
        state.binding = binding;
        self.state.store(state, Ordering::SeqCst);
    }

    pub fn set_recording(&self, recording: bool) {
        let mut state = self.snapshot();
        state.recording = recording;
        self.state.store(state, Ordering::SeqCst);
    }

    /// Exactly one caller may own the hook thread; later callers get `false`.
    pub fn claim_hook_thread(&self) -> bool {
        !self.hook_running.swap(true, Ordering::SeqCst)
    }

    pub fn release_hook_thread(&self) {
        self.hook_running.store(false, Ordering::SeqCst);
    }

    pub fn hook_thread_running(&self) -> bool {
        self.hook_running.load(Ordering::SeqCst)
    }

    /// Installs the application sink. Safe before or after the hook starts.
    pub fn set_sink(&self, sink: Sink) {
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Starts the platform hook unless it is already running. The thread owns
    /// the hook until it stops; a failed start releases the claim so a later
    /// call can retry.
    pub fn ensure_hook(&self) {
        if !self.claim_hook_thread() {
            return;
        }
        let state = self.state();
        let sink = Arc::clone(&self.sink);
        let claim = Arc::clone(&self.hook_running);
        std::thread::spawn(move || {
            let mut dispatcher = Dispatcher::new(state, move |dispatch| {
                if let Some(sink) = sink.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    sink(dispatch);
                }
            });
            let result = run_hook(&mut dispatcher);
            claim.store(false, Ordering::SeqCst);
            if let Err(reason) = result {
                log::error!("Mouse shortcut hook stopped: {reason}");
            }
        });
    }
}

/// The process-wide mouse shortcut runtime.
static RUNTIME: std::sync::LazyLock<Runtime> = std::sync::LazyLock::new(Runtime::new);

pub fn runtime() -> &'static Runtime {
    &RUNTIME
}

/// The hook thread's dispatcher, published for the platform callbacks.
static HOOK: Mutex<Option<Dispatcher>> = Mutex::new(None);

fn with_dispatcher<R>(apply: impl FnOnce(&mut Dispatcher) -> R) -> Option<R> {
    HOOK.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(apply)
}

#[cfg(target_os = "windows")]
fn run_hook(dispatcher: &mut Dispatcher) -> Result<(), String> {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HC_ACTION, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_MOUSE_LL,
    };

    unsafe extern "system" fn callback(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let event = &*(data.0 as *const MSLLHOOKSTRUCT);
            let raw = message.0 as u32;
            let down = match raw {
                0x0207 | 0x020B => true,
                0x0208 | 0x020C => false,
                _ => return CallNextHookEx(None, code, message, data),
            };
            if let Some(button) = windows_button(raw, event.mouseData) {
                let swallow = with_dispatcher(|dispatcher| {
                    dispatcher.handle(button, down, event.flags & LLMHF_INJECTED != 0)
                })
                .unwrap_or(false);
                if swallow {
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, message, data)
    }

    unsafe {
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(callback), None, 0)
            .map_err(|err| err.to_string())?;
        *HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::mem::replace(
            dispatcher,
            Dispatcher::new(Arc::new(SharedState::default()), |_| {}),
        ));
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        let _ = UnhookWindowsHookEx(hook);
        *HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
type EventTapCallback = unsafe extern "C" fn(
    *mut std::ffi::c_void,
    u32,
    *mut std::ffi::c_void,
    *mut std::ffi::c_void,
) -> *mut std::ffi::c_void;

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: EventTapCallback,
        user_info: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn CGEventGetIntegerValueField(event: *mut std::ffi::c_void, field: u32) -> i64;
    fn CGEventSetType(event: *mut std::ffi::c_void, event_type: u32);
    fn CGEventTapEnable(tap: *mut std::ffi::c_void, enable: bool);
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const std::ffi::c_void,
        tap: *mut std::ffi::c_void,
        order: i64,
    ) -> *mut std::ffi::c_void;
    fn CFRunLoopGetCurrent() -> *mut std::ffi::c_void;
    fn CFRunLoopAddSource(
        run_loop: *mut std::ffi::c_void,
        source: *mut std::ffi::c_void,
        mode: *const std::ffi::c_void,
    );
    fn CFRunLoopRun();
    fn CFRelease(object: *mut std::ffi::c_void);
    static kCFRunLoopCommonModes: *const std::ffi::c_void;
}

/// The live event tap, published so the callback can re-enable it.
#[cfg(target_os = "macos")]
static MACOS_TAP: Mutex<usize> = Mutex::new(0);

#[cfg(target_os = "macos")]
fn run_hook(dispatcher: &mut Dispatcher) -> Result<(), String> {
    const MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
    const EVENT_SOURCE_STATE_ID: u32 = 45;
    const NULL_EVENT: u32 = 0;
    const HID_EVENT_TAP: u32 = 0;
    const HEAD_INSERT_EVENT_TAP: u32 = 0;
    const DEFAULT_EVENT_TAP: u32 = 0;
    // kCGEventSourceStateID: 1 = HID system, the only genuine hardware source.
    const HID_STATE_ID: i64 = 1;

    unsafe extern "C" fn callback(
        _proxy: *mut std::ffi::c_void,
        event_type: u32,
        event: *mut std::ffi::c_void,
        _user_info: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        let down = match macos_tap_event(event_type) {
            MacTapEvent::Disabled => {
                // A missed release would leave the button looking held.
                with_dispatcher(Dispatcher::reset);
                let tap = *MACOS_TAP.lock().unwrap_or_else(|e| e.into_inner());
                if tap != 0 {
                    CGEventTapEnable(tap as *mut std::ffi::c_void, true);
                }
                return event;
            }
            MacTapEvent::Button { down } => down,
            MacTapEvent::Ignore => return event,
        };
        let Some(button) = macos_button(CGEventGetIntegerValueField(
            event,
            MOUSE_EVENT_BUTTON_NUMBER,
        )) else {
            return event;
        };
        // Only genuine HID hardware events may toggle or record.
        let injected = CGEventGetIntegerValueField(event, EVENT_SOURCE_STATE_ID) != HID_STATE_ID;
        if with_dispatcher(|dispatcher| dispatcher.handle(button, down, injected)).unwrap_or(false)
        {
            CGEventSetType(event, NULL_EVENT);
        }
        event
    }

    unsafe {
        let mask = (1_u64 << 25) | (1_u64 << 26);
        let tap = CGEventTapCreate(
            HID_EVENT_TAP,
            HEAD_INSERT_EVENT_TAP,
            DEFAULT_EVENT_TAP,
            mask,
            callback,
            std::ptr::null_mut(),
        );
        if tap.is_null() {
            return Err(crate::language::translate_current(
                "Failed to create macOS Event Tap",
            ));
        }
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
        if source.is_null() {
            CFRelease(tap);
            return Err(crate::language::translate_current(
                "Failed to create macOS Event Tap RunLoop source",
            ));
        }
        *HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::mem::replace(
            dispatcher,
            Dispatcher::new(Arc::new(SharedState::default()), |_| {}),
        ));
        *MACOS_TAP.lock().unwrap_or_else(|e| e.into_inner()) = tap as usize;
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
        CFRunLoopRun();
        *MACOS_TAP.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        *HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        CFRelease(source);
        CFRelease(tap);
    }
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_hook(_dispatcher: &mut Dispatcher) -> Result<(), String> {
    Err("Mouse shortcuts are only supported on Windows and macOS".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(binding: Option<MouseButton>, recording: bool) -> State {
        State { binding, recording }
    }

    #[test]
    fn parses_bare_mouse_tokens() {
        assert_eq!(MouseButton::parse("MouseMiddle"), Some(MouseButton::Middle));
        assert_eq!(MouseButton::parse("MouseBack"), Some(MouseButton::Back));
        assert_eq!(
            MouseButton::parse("MouseForward"),
            Some(MouseButton::Forward)
        );
        for alias in ["mousemiddle", " mouseback ", "MOUSEFORWARD"] {
            assert!(MouseButton::parse(alias).is_some(), "{alias}");
        }
    }

    #[test]
    fn rejects_modifier_joined_and_unknown_tokens() {
        for rejected in [
            "Alt+MouseMiddle",
            "MouseMiddle+Alt",
            "Mouse4",
            "Mouse",
            "MouseLeft",
            "",
        ] {
            assert_eq!(MouseButton::parse(rejected), None, "{rejected}");
        }
    }

    #[test]
    fn tokens_round_trip() {
        for button in [MouseButton::Middle, MouseButton::Back, MouseButton::Forward] {
            assert_eq!(MouseButton::parse(button.token()), Some(button));
        }
    }

    #[test]
    fn matching_press_and_release_are_both_swallowed() {
        let press = decide(
            &state(Some(MouseButton::Middle), false),
            MouseButton::Middle,
            true,
            false,
        );
        assert!(press.swallow && press.trigger && press.record.is_none());

        let release = decide(
            &state(Some(MouseButton::Middle), false),
            MouseButton::Middle,
            false,
            false,
        );
        assert!(release.swallow && !release.trigger && release.record.is_none());
    }

    #[test]
    fn unbound_and_other_buttons_pass_through() {
        for (binding, button) in [
            (None, MouseButton::Middle),
            (Some(MouseButton::Middle), MouseButton::Back),
            (Some(MouseButton::Back), MouseButton::Forward),
        ] {
            for down in [true, false] {
                let decision = decide(&state(binding, false), button, down, false);
                assert!(
                    !decision.swallow && !decision.trigger && decision.record.is_none(),
                    "{binding:?} / {button:?} / {down}"
                );
            }
        }
    }

    #[test]
    fn recording_captures_every_button_without_toggling() {
        for button in [MouseButton::Middle, MouseButton::Back, MouseButton::Forward] {
            let press = decide(&state(Some(MouseButton::Middle), true), button, true, false);
            assert!(press.swallow && !press.trigger && press.record == Some(button));

            let release = decide(
                &state(Some(MouseButton::Middle), true),
                button,
                false,
                false,
            );
            assert!(release.swallow && !release.trigger && release.record.is_none());
        }
    }

    #[test]
    fn injected_events_never_trigger_or_record() {
        for recording in [true, false] {
            for down in [true, false] {
                let decision = decide(
                    &state(Some(MouseButton::Middle), recording),
                    MouseButton::Middle,
                    down,
                    true,
                );
                assert!(
                    !decision.swallow && !decision.trigger && decision.record.is_none(),
                    "recording={recording} down={down}"
                );
            }
        }
    }

    #[test]
    fn windows_messages_map_to_buttons() {
        const WM_LBUTTONDOWN: u32 = 0x0201;
        const WM_MBUTTONDOWN: u32 = 0x0207;
        const WM_MBUTTONUP: u32 = 0x0208;
        const WM_XBUTTONDOWN: u32 = 0x020B;
        const WM_XBUTTONUP: u32 = 0x020C;
        const XBUTTON1: u32 = 0x0001;
        const XBUTTON2: u32 = 0x0002;

        assert_eq!(windows_button(WM_MBUTTONDOWN, 0), Some(MouseButton::Middle));
        assert_eq!(windows_button(WM_MBUTTONUP, 0), Some(MouseButton::Middle));
        assert_eq!(
            windows_button(WM_XBUTTONDOWN, XBUTTON1 << 16),
            Some(MouseButton::Back)
        );
        assert_eq!(
            windows_button(WM_XBUTTONUP, XBUTTON2 << 16),
            Some(MouseButton::Forward)
        );
        assert_eq!(windows_button(WM_XBUTTONDOWN, 0x0003 << 16), None);
        assert_eq!(windows_button(WM_LBUTTONDOWN, 0), None);
    }

    #[test]
    fn macos_button_numbers_map_to_buttons() {
        // kCGMouseEventButtonNumber: 0 left, 1 right, 2 middle, 3 back, 4 forward.
        assert_eq!(macos_button(2), Some(MouseButton::Middle));
        assert_eq!(macos_button(3), Some(MouseButton::Back));
        assert_eq!(macos_button(4), Some(MouseButton::Forward));
        for other in [-1, 0, 1, 5] {
            assert_eq!(macos_button(other), None, "{other}");
        }
    }

    #[test]
    fn macos_tap_classifies_disabled_notifications_separately_from_events() {
        const OTHER_MOUSE_DOWN: u32 = 25;
        const OTHER_MOUSE_UP: u32 = 26;
        const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
        const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
        const LEFT_MOUSE_DOWN: u32 = 1;

        // A disabled notification carries no event, so the callback must not
        // read button fields from it.
        assert_eq!(
            macos_tap_event(TAP_DISABLED_BY_TIMEOUT),
            MacTapEvent::Disabled
        );
        assert_eq!(
            macos_tap_event(TAP_DISABLED_BY_USER_INPUT),
            MacTapEvent::Disabled
        );
        assert_eq!(
            macos_tap_event(OTHER_MOUSE_DOWN),
            MacTapEvent::Button { down: true }
        );
        assert_eq!(
            macos_tap_event(OTHER_MOUSE_UP),
            MacTapEvent::Button { down: false }
        );
        assert_eq!(macos_tap_event(LEFT_MOUSE_DOWN), MacTapEvent::Ignore);
    }

    #[test]
    fn state_survives_the_atomic_round_trip() {
        for binding in [
            None,
            Some(MouseButton::Middle),
            Some(MouseButton::Back),
            Some(MouseButton::Forward),
        ] {
            for recording in [true, false] {
                let state = State { binding, recording };
                assert_eq!(State::decode(state.encode()), state);
            }
        }
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    fn recording_dispatcher(runtime: &Runtime) -> (Dispatcher, Arc<Mutex<Vec<Dispatch>>>) {
        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let dispatched = Arc::clone(&dispatched);
            move |dispatch| dispatched.lock().unwrap().push(dispatch)
        };
        (Dispatcher::new(runtime.state(), sink), dispatched)
    }

    #[test]
    fn a_new_runtime_starts_unbound_and_idle() {
        let runtime = Runtime::new();
        assert_eq!(runtime.snapshot(), State::default());
        assert!(!runtime.is_active());
    }

    #[test]
    fn binding_replaces_the_previous_button_and_disabling_clears_it() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        assert!(runtime.is_active());
        assert_eq!(runtime.snapshot().binding, Some(MouseButton::Middle));

        runtime.set_binding(Some(MouseButton::Back));
        assert_eq!(runtime.snapshot().binding, Some(MouseButton::Back));

        runtime.set_binding(None);
        assert!(!runtime.is_active());
        assert_eq!(runtime.snapshot().binding, None);
    }

    #[test]
    fn recording_is_independent_of_the_binding() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        runtime.set_recording(true);
        assert_eq!(
            runtime.snapshot(),
            State {
                binding: Some(MouseButton::Middle),
                recording: true
            }
        );
        runtime.set_recording(false);
        assert!(!runtime.snapshot().recording);
        assert_eq!(runtime.snapshot().binding, Some(MouseButton::Middle));
    }

    #[test]
    fn the_hook_thread_claims_exactly_one_starter() {
        let runtime = Arc::new(Runtime::new());
        let claimed = Arc::new(Mutex::new(Vec::new()));
        let starters = (0..8)
            .map(|_| {
                let runtime = Arc::clone(&runtime);
                let claimed = Arc::clone(&claimed);
                std::thread::spawn(move || {
                    claimed.lock().unwrap().push(runtime.claim_hook_thread())
                })
            })
            .collect::<Vec<_>>();
        for starter in starters {
            starter.join().unwrap();
        }
        let claimed = claimed.lock().unwrap();
        assert_eq!(claimed.iter().filter(|won| **won).count(), 1);
        assert!(runtime.hook_thread_running());
    }

    #[test]
    fn a_failed_hook_releases_the_claim_so_it_can_retry() {
        let runtime = Runtime::new();
        assert!(runtime.claim_hook_thread());
        runtime.release_hook_thread();
        assert!(!runtime.hook_thread_running());
        assert!(runtime.claim_hook_thread());
    }

    #[test]
    fn pressed_events_dispatch_exactly_once_per_press() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        let (mut dispatcher, dispatched) = recording_dispatcher(&runtime);

        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        assert!(dispatcher.handle(MouseButton::Middle, false, false));
        assert_eq!(*dispatched.lock().unwrap(), vec![Dispatch::Toggle]);
    }

    #[test]
    fn recording_delivers_the_button_and_never_toggles() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        runtime.set_recording(true);
        let (mut dispatcher, dispatched) = recording_dispatcher(&runtime);

        assert!(dispatcher.handle(MouseButton::Forward, true, false));
        assert!(dispatcher.handle(MouseButton::Forward, false, false));
        assert_eq!(
            *dispatched.lock().unwrap(),
            vec![Dispatch::Recorded(MouseButton::Forward)]
        );
    }

    #[test]
    fn a_missed_release_cannot_double_toggle_a_held_button() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        let (mut dispatcher, dispatched) = recording_dispatcher(&runtime);

        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        // A held button repeats presses; only the first one toggles.
        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        assert!(dispatcher.handle(MouseButton::Middle, false, false));
        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        assert_eq!(dispatched.lock().unwrap().len(), 2);
    }

    #[test]
    fn injected_presses_neither_toggle_nor_advance_recording() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        let (mut dispatcher, dispatched) = recording_dispatcher(&runtime);

        assert!(!dispatcher.handle(MouseButton::Middle, true, true));
        assert!(dispatched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_reset_after_a_missed_release_lets_the_next_press_toggle() {
        let runtime = Runtime::new();
        runtime.set_binding(Some(MouseButton::Middle));
        let (mut dispatcher, dispatched) = recording_dispatcher(&runtime);

        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        // A disabled tap can lose the release; the press must not look held.
        dispatcher.reset();
        assert!(dispatcher.handle(MouseButton::Middle, true, false));
        assert_eq!(
            *dispatched.lock().unwrap(),
            vec![Dispatch::Toggle, Dispatch::Toggle]
        );
    }

    #[test]
    fn the_state_handle_reflects_runtime_updates() {
        let runtime = Runtime::new();
        let state = runtime.state();
        assert_eq!(state.load(Ordering::SeqCst), State::default());
        runtime.set_binding(Some(MouseButton::Back));
        assert_eq!(
            state.load(Ordering::SeqCst).binding,
            Some(MouseButton::Back)
        );
    }
}
