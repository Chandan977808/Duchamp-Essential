//! System soft-keyboard bridge for the custom embedder.
//!
//! Flutter only opens the Android IME through the `flutter/textinput` platform
//! channel. The custom embedder previously registered no
//! `platform_message_callback`, so those messages were dropped and tapping any
//! TextField never produced a keyboard. This module:
//!
//! 1. receives framework channel messages (`TextInput.setClient/show/hide/...`),
//! 2. drives a hidden anchor `EditText` inside DuchampActivity so the real
//!    system IME (GBoard, SwiftKey, ...) opens with full autocorrect,
//! 3. forwards anchor edits back to the framework as
//!    `TextInputClient.updateEditingState`, and IME actions as
//!    `TextInputClient.performAction`,
//! 4. answers every message that carries a response handle so framework
//!    futures never hang.

use core::ffi::c_void;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

static ENGINE: AtomicUsize = AtomicUsize::new(0);
static ACTIVITY_PTR: AtomicUsize = AtomicUsize::new(0);
static CLIENT_ID: AtomicI64 = AtomicI64::new(-1);

/// Called by lib.rs right after `FlutterEngineRun` succeeds.
pub fn set_engine(engine: usize) {
    ENGINE.store(engine, Ordering::Release);
}

/// Called by lib.rs when ANativeActivity hands us the activity pointer.
pub fn set_activity(activity: usize) {
    ACTIVITY_PTR.store(activity, Ordering::Release);
}

/// Raw ANativeActivity fields we need (offsets match the NDK struct:
/// callbacks@0, vm@8, env@16, clazz@24).
#[repr(C)]
struct ActivityPtrs {
    _callbacks: usize,
    vm: usize,
    _env: usize,
    clazz: usize,
}

fn activity_ptrs() -> Option<(usize, usize)> {
    let raw = ACTIVITY_PTR.load(Ordering::Acquire);
    if raw == 0 {
        return None;
    }
    let fields = unsafe { &*(raw as *const ActivityPtrs) };
    if fields.vm == 0 || fields.clazz == 0 {
        return None;
    }
    Some((fields.vm, fields.clazz))
}

// ---------------------------------------------------------------------------
// Engine message plumbing (offset-matched to flutter_embedder.h)
// ---------------------------------------------------------------------------

const TEXT_INPUT_CHANNEL: &[u8] = b"flutter/textinput\0";
const JSON_NULL: &[u8] = b"null";

#[repr(C)]
pub struct InMessage {
    struct_size: usize,
    channel: *const u8,
    message: *const u8,
    message_size: usize,
    response_handle: *const c_void,
}

#[repr(C)]
struct OutMessage {
    struct_size: usize,
    channel: *const u8,
    message: *const u8,
    message_size: usize,
    response_handle: *const c_void,
}

unsafe extern "C" {
    fn FlutterEngineSendPlatformMessage(engine: *mut c_void, message: *const OutMessage) -> i32;
    fn FlutterEngineSendPlatformMessageResponse(
        engine: *mut c_void,
        handle: *const c_void,
        data: *const u8,
        data_length: usize,
    ) -> i32;
}

fn send_to_framework(payload: &[u8]) -> bool {
    let engine = ENGINE.load(Ordering::Acquire);
    if engine == 0 || payload.is_empty() {
        return false;
    }
    let message = OutMessage {
        struct_size: 40,
        channel: TEXT_INPUT_CHANNEL.as_ptr(),
        message: payload.as_ptr(),
        message_size: payload.len(),
        response_handle: core::ptr::null(),
    };
    unsafe { FlutterEngineSendPlatformMessage(engine as *mut c_void, &message) == 0 }
}

// ---------------------------------------------------------------------------
// Minimal JSON helpers (no serde dependency; envelopes are small and known)
// ---------------------------------------------------------------------------

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Find the string value for an exact key whose value contains no escapes
/// (sufficient for "method").
fn find_plain_string<'a>(hay: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\":\"");
    let start = hay.find(&pattern)? + pattern.len();
    let rest = &hay[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Parse an integer that immediately follows `prefix`.
fn find_int_after(hay: &str, prefix: &str) -> Option<i64> {
    let start = hay.find(prefix)? + prefix.len();
    let rest = hay[start..].trim_start();
    let mut end = 0;
    let bytes = rest.as_bytes();
    if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'+') {
        end += 1;
    }
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 {
        return None;
    }
    rest[..end].parse::<i64>().ok()
}

/// Decode a JSON string body (contents between the quotes, escapes included).
fn decode_json_body(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                let value = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
                if (0xD800..0xDC00).contains(&value) {
                    // High surrogate: look for the matching low surrogate.
                    if chars.next() == Some('\\') && chars.next() == Some('u') {
                        let low: String = chars.by_ref().take(4).collect();
                        let low_value = u32::from_str_radix(&low, 16).unwrap_or(0xFFFD);
                        if (0xDC00..0xE000).contains(&low_value) {
                            let combined =
                                0x10000 + ((value - 0xD800) << 10) + (low_value - 0xDC00);
                            if let Some(c) = char::from_u32(combined) {
                                out.push(c);
                                continue;
                            }
                        }
                    }
                    out.push('\u{FFFD}');
                } else {
                    out.push(char::from_u32(value).unwrap_or('\u{FFFD}'));
                }
            }
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// Read an escaped JSON string value for `key` (used for "text").
fn find_escaped_string(hay: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\":\"");
    let start = hay.find(&pattern)? + pattern.len();
    let mut end = start;
    let bytes = hay.as_bytes();
    while end < bytes.len() {
        match bytes[end] {
            b'\\' => end += 2,
            b'"' => break,
            _ => end += 1,
        }
    }
    if end >= bytes.len() {
        return None;
    }
    Some(decode_json_body(&hay[start..end]))
}

// ---------------------------------------------------------------------------
// Outgoing framework messages
// ---------------------------------------------------------------------------

fn send_editing_state(text: &str, base: i64, extent: i64) {
    let client = CLIENT_ID.load(Ordering::Acquire);
    if client < 0 {
        return;
    }
    let payload = format!(
        "{{\"method\":\"TextInputClient.updateEditingState\",\"args\":[{client},\
{{\"text\":\"{}\",\"selectionBase\":{base},\"selectionExtent\":{extent},\
\"composingBase\":-1,\"composingExtent\":-1}}]}}",
        json_escape(text)
    );
    send_to_framework(payload.as_bytes());
}

fn send_perform_action(action: &str) {
    let client = CLIENT_ID.load(Ordering::Acquire);
    if client < 0 {
        return;
    }
    let payload = format!(
        "{{\"method\":\"TextInputClient.performAction\",\"args\":[{client},\"{action}\"]}}"
    );
    send_to_framework(payload.as_bytes());
}

// ---------------------------------------------------------------------------
// Java bridge: drive the anchor EditText inside DuchampActivity
// ---------------------------------------------------------------------------

fn call_activity_method(name: &str, signature: &str, args: &[jni::objects::JValue]) -> bool {
    let Some((vm_raw, activity_raw)) = activity_ptrs() else {
        return false;
    };
    let Ok(vm) = (unsafe { jni::JavaVM::from_raw(vm_raw as *mut jni::sys::JavaVM) }) else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return false;
    };
    env.with_local_frame(16, |env| {
        let activity = unsafe { jni::objects::JObject::from_raw(activity_raw as jni::sys::jobject) };
        env.call_method(&activity, name, signature, args)?;
        Ok::<(), jni::errors::Error>(())
    })
    .is_ok()
}

fn ime_reset() {
    call_activity_method("duchampImeReset", "()V", &[]);
}

fn ime_show() {
    call_activity_method("duchampImeShow", "()V", &[]);
}

fn ime_hide() {
    call_activity_method("duchampImeHide", "()V", &[]);
}

fn ime_set_state(text: &str, base: i64, extent: i64) {
    let Some((vm_raw, activity_raw)) = activity_ptrs() else {
        return;
    };
    let Ok(vm) = (unsafe { jni::JavaVM::from_raw(vm_raw as *mut jni::sys::JavaVM) }) else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let _ = env.with_local_frame(16, |env| {
        let activity = unsafe { jni::objects::JObject::from_raw(activity_raw as jni::sys::jobject) };
        let text_jstring = env.new_string(text)?;
        env.call_method(
            &activity,
            "duchampImeSetState",
            "(Ljava/lang/String;II)V",
            &[
                (&text_jstring).into(),
                jni::objects::JValue::Int(base.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
                jni::objects::JValue::Int(extent.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
            ],
        )?;
        Ok::<(), jni::errors::Error>(())
    });
}

// ---------------------------------------------------------------------------
// Inbound channel handling
// ---------------------------------------------------------------------------

pub unsafe extern "C" fn duchamp_platform_message_callback(
    message: *const InMessage,
    _user_data: *mut c_void,
) {
    if message.is_null() {
        return;
    }
    let message = unsafe { &*message };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        handle_message(message)
    }));
}

unsafe fn handle_message(message: &InMessage) {
    // Anything with a response handle must get one or Dart futures hang.
    if !message.response_handle.is_null() {
        let engine = ENGINE.load(Ordering::Acquire);
        if engine != 0 {
            unsafe {
                FlutterEngineSendPlatformMessageResponse(
                    engine as *mut c_void,
                    message.response_handle,
                    JSON_NULL.as_ptr(),
                    JSON_NULL.len(),
                )
            };
        }
    }
    if message.channel.is_null() || message.message.is_null() {
        return;
    }
    let channel =
        core::ffi::CStr::from_ptr(message.channel as *const core::ffi::c_char).to_string_lossy();
    if channel != "flutter/textinput" {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(message.message, message.message_size) };
    let payload = String::from_utf8_lossy(slice).into_owned();
    let Some(method) = find_plain_string(&payload, "method") else {
        return;
    };
    match method {
        "TextInput.setClient" => {
            if let Some(id) = find_int_after(&payload, "\"args\":[") {
                CLIENT_ID.store(id, Ordering::Release);
                ime_reset();
            }
        }
        "TextInput.show" => ime_show(),
        "TextInput.hide" => ime_hide(),
        "TextInput.clearClient" => {
            CLIENT_ID.store(-1, Ordering::Release);
            ime_hide();
        }
        "TextInput.setEditingState" => {
            let Some(text) = find_escaped_string(&payload, "text") else {
                return;
            };
            let base = find_int_after(&payload, "\"selectionBase\":").unwrap_or(-1);
            let extent = find_int_after(&payload, "\"selectionExtent\":").unwrap_or(-1);
            ime_set_state(&text, base, extent);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Java -> Rust callbacks (declared as static natives in DuchampActivity)
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_saan_duchamp_essential_DuchampActivity_duchampImeUpdate(
    mut env: jni::JNIEnv,
    _: jni::objects::JClass,
    text: jni::objects::JString,
    base: jni::sys::jint,
    extent: jni::sys::jint,
) {
    if CLIENT_ID.load(Ordering::Acquire) < 0 {
        return;
    }
    let Ok(jtext) = env.get_string(&text) else {
        return;
    };
    let text: String = jtext.into();
    send_editing_state(&text, base as i64, extent as i64);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_saan_duchamp_essential_DuchampActivity_duchampImeAction(
    _: jni::JNIEnv,
    _: jni::objects::JClass,
    action: jni::sys::jint,
) {
    let name = match action {
        0 => "TextInputAction.done",
        1 => "TextInputAction.go",
        2 => "TextInputAction.search",
        3 => "TextInputAction.next",
        4 => "TextInputAction.newline",
        _ => return,
    };
    send_perform_action(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_json_text() {
        assert_eq!(json_escape("ab\"c\\d\ne\u{1}"), "ab\\\"c\\\\d\\ne\\u0001");
        assert_eq!(json_escape("héllo 東"), "héllo 東");
    }

    #[test]
    fn decodes_escaped_json_text() {
        assert_eq!(decode_json_body("a\\nb\\u0041\\ud83d\\ude00"), "a\nbA😀");
        assert_eq!(decode_json_body("plain"), "plain");
    }

    #[test]
    fn reads_method_and_client_id() {
        let payload = "{\"method\":\"TextInput.setClient\",\"args\":[7,{\"inputType\":null}]}";
        assert_eq!(find_plain_string(payload, "method"), Some("TextInput.setClient"));
        assert_eq!(find_int_after(payload, "\"args\":["), Some(7));
    }

    #[test]
    fn reads_editing_state() {
        let payload = "{\"method\":\"TextInput.setEditingState\",\"args\":[{\"text\":\"a\\\"b\",\"selectionBase\":3,\"selectionExtent\":5}]}";
        assert_eq!(find_escaped_string(payload, "text"), Some("a\"b".to_string()));
        assert_eq!(find_int_after(payload, "\"selectionBase\":"), Some(3));
        assert_eq!(find_int_after(payload, "\"selectionExtent\":"), Some(5));
    }

    #[test]
    fn out_of_range_selections_default_to_minus_one() {
        let payload = "{\"method\":\"TextInput.setEditingState\",\"args\":[]}";
        assert_eq!(find_int_after(payload, "\"selectionBase\":"), None);
        assert_eq!(find_plain_string(payload, "method"), Some("TextInput.setEditingState"));
    }
}
