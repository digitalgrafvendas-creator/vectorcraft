//! JNI entrypoint (`android_main`) and `VectorCraftActivity` bridge.
//!
//! All `unsafe` required by Android's `NativeActivity` C ABI symbol export lives strictly in this
//! module with explicit `// SAFETY:` comments.

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{GlobalRef, JClass, JFloatArray, JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jint, jlong};
use winit::platform::android::activity::AndroidApp;

use crate::files::SafBridge;
use crate::shell;
use crate::stylus::{MotionBatch, unpack_samples};

struct ActivityHandle {
    vm: JavaVM,
    activity: GlobalRef,
}

static ACTIVITY: OnceLock<Mutex<Option<ActivityHandle>>> = OnceLock::new();

fn activity_slot() -> &'static Mutex<Option<ActivityHandle>> {
    ACTIVITY.get_or_init(|| Mutex::new(None))
}

fn with_activity<R>(f: impl FnOnce(&mut JNIEnv<'_>, &JObject) -> Result<R, String>) -> Result<R, String> {
    let guard = activity_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(handle) = guard.as_ref() else {
        return Err("Android Activity is not registered yet".into());
    };
    let mut env = handle.vm.attach_current_thread().map_err(|e| e.to_string())?;
    f(&mut env, handle.activity.as_obj())
}

/// SAF bridge calling methods on `VectorCraftActivity` via JNI.
pub struct JniSafBridge;

impl SafBridge for JniSafBridge {
    fn launch_open(&self, ticket: u64, multiple: bool, mime_types: &[String]) {
        let joined = mime_types.join(",");
        let _ = with_activity(|env, act| {
            let mimes = env.new_string(&joined).map_err(|e| e.to_string())?;
            let mimes_obj = JObject::from(mimes);
            env.call_method(
                act,
                "openSafPicker",
                "(JZLjava/lang/String;)V",
                &[JValue::Long(ticket as jlong), JValue::Bool(jboolean::from(multiple)), JValue::Object(&mimes_obj)],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        });
    }

    fn launch_save(&self, ticket: u64, file_name: &str, mime_type: &str) {
        let _ = with_activity(|env, act| {
            let name = env.new_string(file_name).map_err(|e| e.to_string())?;
            let mime = env.new_string(mime_type).map_err(|e| e.to_string())?;
            let name_obj = JObject::from(name);
            let mime_obj = JObject::from(mime);
            env.call_method(
                act,
                "saveSafPicker",
                "(JLjava/lang/String;Ljava/lang/String;)V",
                &[JValue::Long(ticket as jlong), JValue::Object(&name_obj), JValue::Object(&mime_obj)],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        });
    }

    fn write_uri(&self, uri: &str, bytes: &[u8]) -> Result<(), String> {
        with_activity(|env, act| {
            let uri_str = env.new_string(uri).map_err(|e| e.to_string())?;
            let data = env.byte_array_from_slice(bytes).map_err(|e| e.to_string())?;
            let uri_obj = JObject::from(uri_str);
            let data_obj = JObject::from(data);
            let ok = env
                .call_method(act, "writeSafUri", "(Ljava/lang/String;[B)Z", &[JValue::Object(&uri_obj), JValue::Object(&data_obj)])
                .map_err(|e| e.to_string())?
                .z()
                .map_err(|e| e.to_string())?;
            if ok { Ok(()) } else { Err("failed to write Android content URI".into()) }
        })
    }
}

pub fn set_soft_keyboard_visible(visible: bool) {
    let _ = with_activity(|env, act| {
        env.call_method(act, "setSoftKeyboardVisible", "(Z)V", &[JValue::Bool(jboolean::from(visible))])
            .map_err(|e| e.to_string())?;
        Ok(())
    });
}

pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    with_activity(|env, act| {
        let s = env.new_string(text).map_err(|e| e.to_string())?;
        let obj = JObject::from(s);
        env.call_method(act, "setClipboardText", "(Ljava/lang/String;)V", &[JValue::Object(&obj)]).map_err(|e| e.to_string())?;
        Ok(())
    })
}

pub fn get_clipboard_text() -> Option<String> {
    with_activity(|env, act| {
        let val = env.call_method(act, "getClipboardText", "()Ljava/lang/String;", &[]).map_err(|e| e.to_string())?;
        let obj = val.l().map_err(|e| e.to_string())?;
        if obj.is_null() {
            return Ok(None);
        }
        let jstr = JString::from(obj);
        let text: String = env.get_string(&jstr).map_err(|e| e.to_string())?.into();
        Ok(Some(text))
    })
    .ok()
    .flatten()
}

// SAFETY: `android_activity` looks up the unmangled `android_main` symbol from `libvectorcraft_android.so`.
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    android_logger::init_once(android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("VectorCraft"));
    if let Err(err) = vectorcraft_engine::guard::catch_panic(|| shell::run_android(app)) {
        log::error!("VectorCraft Android panicked: {err}");
    }
}

// SAFETY: Called by `VectorCraftActivity` via JNI with a valid `JNIEnv` and `activity` reference.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeRegisterActivity(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity: JObject<'_>,
) {
    let Ok(vm) = env.get_java_vm() else { return };
    let Ok(global) = env.new_global_ref(activity) else { return };
    *activity_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(ActivityHandle { vm, activity: global });
}

// SAFETY: Called by `VectorCraftActivity` via JNI with a valid `jfloatArray` of packed 5-float samples.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnPointerBatch(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    action: jint,
    pointer_id: jint,
    tool_type: jint,
    buttons: jint,
    samples: JFloatArray<'_>,
) {
    let Ok(len) = env.get_array_length(&samples) else { return };
    if len <= 0 {
        return;
    }
    let mut buf = vec![0.0_f32; len as usize];
    if env.get_float_array_region(&samples, 0, &mut buf).is_err() {
        return;
    }
    let unpacked = unpack_samples(&buf);
    if unpacked.is_empty() {
        return;
    }
    shell::hub().push_motion(MotionBatch { action, pointer_id, tool_type, buttons, samples: unpacked });
}

// SAFETY: Called by `VectorCraftActivity` via JNI when the IME commits text.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnTextCommit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) {
    if let Ok(s) = env.get_string(&text) {
        shell::hub().push_text_commit(s.into());
    }
}

// SAFETY: Called by `VectorCraftActivity` via JNI on hardware/IME key events.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnKeyEvent(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    key_code: jint,
    pressed: jboolean,
    meta_state: jint,
) {
    shell::hub().push_key(key_code, pressed != 0, meta_state);
}

// SAFETY: Called by `VectorCraftActivity` via JNI when SAF open picker returns mirrored local paths and URIs.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnSafOpened(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    ticket: jlong,
    local_paths: JObjectArray<'_>,
    content_uris: JObjectArray<'_>,
) {
    let Some(files) = shell::hub().files() else { return };
    let count = env.get_array_length(&local_paths).unwrap_or(0).max(0);
    let mut pairs = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(path_obj) = env.get_object_array_element(&local_paths, idx) else { continue };
        let Ok(uri_obj) = env.get_object_array_element(&content_uris, idx) else { continue };
        let path_jstr = JString::from(path_obj);
        let uri_jstr = JString::from(uri_obj);
        let Ok(path_s) = env.get_string(&path_jstr) else { continue };
        let Ok(uri_s) = env.get_string(&uri_jstr) else { continue };
        let path_str: String = path_s.into();
        let uri_str: String = uri_s.into();
        pairs.push((PathBuf::from(path_str), uri_str));
    }
    files.on_saf_opened(ticket as u64, pairs);
}

// SAFETY: Called by `VectorCraftActivity` via JNI when SAF save picker returns a mirror path and URI.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnSafSaved(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    ticket: jlong,
    local_path: JString<'_>,
    content_uri: JString<'_>,
) {
    let Some(files) = shell::hub().files() else { return };
    let Ok(path_s) = env.get_string(&local_path) else { return };
    let Ok(uri_s) = env.get_string(&content_uri) else { return };
    let path_str: String = path_s.into();
    let uri_str: String = uri_s.into();
    files.on_saf_saved(ticket as u64, PathBuf::from(path_str), uri_str);
}

// SAFETY: Called by `VectorCraftActivity` via JNI when SAF picker is cancelled.
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_vectorcraft_VectorCraftActivity_nativeOnSafCancelled(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    ticket: jlong,
) {
    if let Some(files) = shell::hub().files() {
        files.on_saf_cancelled(ticket as u64);
    }
}
