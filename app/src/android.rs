//! Android: звуковой библиотеке (cpal) нужны Java-машина и Android-контекст —
//! через них она спрашивает у системы список микрофонов и динамиков. Tauri
//! их сам не передаёт, поэтому при запуске берём их у WebView и кладём в
//! `ndk_context`. Пока этого не случилось, к звуку обращаться нельзя:
//! [`wait_ready`] ждёт.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

use tauri::Manager;

#[derive(Clone, Copy, PartialEq, Eq)]
enum InitState {
    Pending,
    Ready,
    Failed,
}

static READY: (Mutex<InitState>, Condvar) = (Mutex::new(InitState::Pending), Condvar::new());
static CONTEXT: Once = Once::new();

/// Пробуждаем ожидающие команды и при ошибке JNI, сохраняя уже готовый контекст.
fn finish_init(state: InitState) {
    let mut ready = READY.0.lock().unwrap_or_else(|error| error.into_inner());
    if *ready != InitState::Ready {
        *ready = state;
    }
    READY.1.notify_all();
}

/// Передаёт Java-машину и контекст приложения звуковой библиотеке один раз за запуск.
pub fn init(app: &tauri::App) {
    let Some(window) = app.get_webview_window("main") else {
        eprintln!("android: нет главного окна, звук будет недоступен");
        finish_init(InitState::Failed);
        return;
    };
    let result = window.with_webview(|webview| {
        webview.jni_handle().exec(|env, activity, _webview| {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let vm = env.get_java_vm()?;
                // Глобальная ссылка нужна до конца процесса, поэтому храним
                // application context, который переживает пересоздание Activity.
                let context = env
                    .call_method(
                        activity,
                        "getApplicationContext",
                        "()Landroid/content/Context;",
                        &[],
                    )?
                    .l()?;
                if context.is_null() {
                    return Err(jni::errors::Error::NullPtr("application context"));
                }
                let context = env.new_global_ref(context)?;
                CONTEXT.call_once(move || {
                    // SAFETY: Once гарантирует единственную инициализацию,
                    // а JavaVM и глобальная ссылка живут до завершения процесса.
                    unsafe {
                        ndk_context::initialize_android_context(
                            vm.get_java_vm_pointer().cast(),
                            context.as_obj().as_raw().cast(),
                        );
                    }
                    std::mem::forget(context);
                });
                Ok::<(), jni::errors::Error>(())
            }));
            match result {
                Ok(Ok(())) => {
                    finish_init(InitState::Ready);
                    return;
                }
                Ok(Err(error)) => eprintln!("android: ошибка инициализации JNI: {error}"),
                Err(panic) => {
                    let reason = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("причина не указана");
                    eprintln!("android: паника при инициализации JNI: {reason}");
                }
            }
            // Если причина в Java, в журнал попадёт и стек исходного исключения.
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            finish_init(InitState::Failed);
        });
    });
    if let Err(e) = result {
        eprintln!("android: {e}");
        finish_init(InitState::Failed);
    }
}

/// Ждёт, пока звуковая библиотека получит Android-контекст (обычно он
/// готов раньше, чем интерфейс успевает что-то попросить).
pub fn wait_ready() -> Result<(), String> {
    let (ready, changed) = &READY;
    let guard = ready.lock().unwrap();
    let (guard, _) = changed
        .wait_timeout_while(guard, Duration::from_secs(10), |ready| *ready == InitState::Pending)
        .unwrap();
    match *guard {
        InitState::Ready => Ok(()),
        InitState::Pending => Err("звук ещё не готов: перезапустите программу".into()),
        InitState::Failed => {
            Err("не удалось подготовить звук Android: перезапустите программу".into())
        }
    }
}

/// Кадр с камеры телефона (`CameraCapture.kt`, CameraX `YUV_420_888`):
/// собираем I420 и отдаём камере звонка. Плоскости читаем прямо из памяти
/// Java (direct `ByteBuffer`), без копирования в Kotlin.
///
/// Паника не должна уйти в Java — там это падение всей программы.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_addfsw_poigrulkiny_CameraCapture_nativeCameraFrame(
    env: jni::JNIEnv,
    _this: jni::objects::JObject,
    width: jni::sys::jint,
    height: jni::sys::jint,
    y: jni::objects::JByteBuffer,
    y_stride: jni::sys::jint,
    u: jni::objects::JByteBuffer,
    v: jni::objects::JByteBuffer,
    uv_stride: jni::sys::jint,
    uv_pixel_stride: jni::sys::jint,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let plane = |buffer: &jni::objects::JByteBuffer| -> Option<&[u8]> {
            let ptr = env.get_direct_buffer_address(buffer).ok()?;
            let len = env.get_direct_buffer_capacity(buffer).ok()?;
            // SAFETY: буфер живёт, пока Kotlin не закрыл кадр, а закрывает он
            // его после возврата из этой функции.
            (!ptr.is_null()).then(|| unsafe { std::slice::from_raw_parts(ptr, len) })
        };
        let (Some(y), Some(u), Some(v)) = (plane(&y), plane(&u), plane(&v)) else { return };
        let (w, h) = (width.max(0) as usize & !1, height.max(0) as usize & !1);
        let (y_stride, uv_stride, step) =
            (y_stride.max(0) as usize, uv_stride.max(0) as usize, uv_pixel_stride.max(1) as usize);
        // Проверяем, что плоскости не короче, чем обещают размеры.
        let (cw, ch) = (w / 2, h / 2);
        let y_ok = h == 0 || y.len() >= (h - 1) * y_stride + w;
        let uv_need = if ch == 0 { 0 } else { (ch - 1) * uv_stride + (cw.max(1) - 1) * step + 1 };
        if w < 2 || h < 2 || !y_ok || u.len() < uv_need || v.len() < uv_need {
            return;
        }
        let Some(frame) = vwf_client::camera::I420::from_planes(
            w as u32, h as u32, y, y_stride, u, v, uv_stride, step,
        ) else {
            return;
        };
        vwf_client::camera::android::push_frame(frame);
    }));
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PresenceConfigInput {
    user_id: String,
    channels: Vec<PresenceChannelInput>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PresenceChannelInput {
    id: String,
    name: String,
    topic: String,
    secret: vwf_nat::channel::ChannelSecret,
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PresenceVerdict {
    Ignore,
    Text {
        channel_id: String,
        channel_name: String,
        sender_name: String,
        text: String,
        time_ms: u64,
    },
    CallOffer {
        channel_id: String,
        channel_name: String,
        call_id: u64,
        caller_name: String,
        video: bool,
    },
    CallStop {
        channel_id: String,
        call_id: u64,
    },
}

fn inspect_envelope(config_json: &str, topic: &str, wire: &str) -> PresenceVerdict {
    let Ok(config) = serde_json::from_str::<PresenceConfigInput>(config_json) else {
        return PresenceVerdict::Ignore;
    };
    let Some(ch) = config.channels.iter().find(|c| c.topic == topic) else {
        return PresenceVerdict::Ignore;
    };
    let Ok(env) = ch.secret.open(wire) else {
        return PresenceVerdict::Ignore;
    };
    let is_mine = env.sender_id == config.user_id;
    match env.payload {
        vwf_nat::channel::ChannelPayload::Text { text } => {
            if is_mine {
                PresenceVerdict::Ignore
            } else {
                PresenceVerdict::Text {
                    channel_id: ch.id.clone(),
                    channel_name: ch.name.clone(),
                    sender_name: if env.sender_name.is_empty() {
                        ch.name.clone()
                    } else {
                        env.sender_name
                    },
                    text,
                    time_ms: env.time_ms,
                }
            }
        }
        vwf_nat::channel::ChannelPayload::CallOffer { call_id, video, .. } => {
            if is_mine {
                PresenceVerdict::Ignore
            } else {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                if now_ms.saturating_sub(env.time_ms) > 90_000 {
                    return PresenceVerdict::Ignore;
                }
                PresenceVerdict::CallOffer {
                    channel_id: ch.id.clone(),
                    channel_name: ch.name.clone(),
                    call_id,
                    caller_name: if env.sender_name.is_empty() {
                        ch.name.clone()
                    } else {
                        env.sender_name
                    },
                    video,
                }
            }
        }
        vwf_nat::channel::ChannelPayload::CallAnswered { call_id } => {
            if is_mine {
                PresenceVerdict::CallStop { channel_id: ch.id.clone(), call_id }
            } else {
                PresenceVerdict::Ignore
            }
        }
        vwf_nat::channel::ChannelPayload::CallEnd { call_id }
        | vwf_nat::channel::ChannelPayload::CallDecline { call_id } => {
            PresenceVerdict::CallStop { channel_id: ch.id.clone(), call_id }
        }
        _ => PresenceVerdict::Ignore,
    }
}

/// Разбор и расшифровка сообщения из фонового сервиса Android (`PresenceService.kt`).
/// Паника не должна уйти в Java — там это падение всего процесса.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_addfsw_poigrulkiny_PresenceService_nativeInspectEnvelope<
    'local,
>(
    mut env: jni::JNIEnv<'local>,
    _this: jni::objects::JObject<'local>,
    config_json: jni::objects::JString<'local>,
    topic: jni::objects::JString<'local>,
    wire: jni::objects::JString<'local>,
) -> jni::sys::jstring {
    let json = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> String {
        let cfg: String = env.get_string(&config_json).map(Into::into).unwrap_or_default();
        let top: String = env.get_string(&topic).map(Into::into).unwrap_or_default();
        let msg: String = env.get_string(&wire).map(Into::into).unwrap_or_default();
        let verdict = inspect_envelope(&cfg, &top, &msg);
        serde_json::to_string(&verdict).unwrap_or_else(|_| r#"{"kind":"ignore"}"#.into())
    }))
    .unwrap_or_else(|_| r#"{"kind":"ignore"}"#.into());

    env.new_string(json).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}
