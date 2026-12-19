//! Android: звуковой библиотеке (cpal) нужны Java-машина и Android-контекст —
//! через них она спрашивает у системы список микрофонов и динамиков. Tauri
//! их сам не передаёт, поэтому при запуске берём их у WebView и кладём в
//! `ndk_context`. Пока этого не случилось, к звуку обращаться нельзя:
//! [`wait_ready`] ждёт.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

fn clear_jni_exception(env: &jni::JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn read_jstring(env: &mut jni::JNIEnv, s: &jni::objects::JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    match env.get_string(s) {
        Ok(val) => Some(val.into()),
        Err(_) => {
            clear_jni_exception(env);
            None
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
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !vwf_client::camera::android::is_active() {
            return;
        }
        if width <= 1 || height <= 1 || y_stride <= 0 || uv_stride <= 0 || uv_pixel_stride <= 0 {
            return;
        }
        let plane = |buffer: &jni::objects::JByteBuffer| -> Option<&[u8]> {
            if buffer.is_null() {
                return None;
            }
            let ptr = match env.get_direct_buffer_address(buffer) {
                Ok(ptr) => ptr,
                Err(_) => {
                    clear_jni_exception(&env);
                    return None;
                }
            };
            let len = match env.get_direct_buffer_capacity(buffer) {
                Ok(len) => len,
                Err(_) => {
                    clear_jni_exception(&env);
                    return None;
                }
            };
            // SAFETY: буфер живёт, пока Kotlin не закрыл кадр, а закрывает он
            // его после возврата из этой функции.
            (!ptr.is_null()).then(|| unsafe { std::slice::from_raw_parts(ptr, len) })
        };
        let (Some(y), Some(u), Some(v)) = (plane(&y), plane(&u), plane(&v)) else { return };
        let (w, h) = (width as usize & !1, height as usize & !1);
        let (y_stride, uv_stride, step) =
            (y_stride as usize, uv_stride as usize, uv_pixel_stride as usize);
        if w < 2 || h < 2 {
            return;
        }
        let (cw, ch) = (w / 2, h / 2);
        // Проверяем размеры через checked-арифметику, исключая переполнение.
        let Some(y_need) = h
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(y_stride))
            .and_then(|off| off.checked_add(w))
        else {
            return;
        };
        let Some(uv_need) = ch
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(uv_stride))
            .and_then(|off| {
                cw.checked_sub(1)
                    .and_then(|cols| cols.checked_mul(step))
                    .and_then(|x| off.checked_add(x))
            })
            .and_then(|off| off.checked_add(1))
        else {
            return;
        };
        if y.len() < y_need || u.len() < uv_need || v.len() < uv_need {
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
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    signal_url: String,
    channels: Vec<PresenceChannelInput>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PresenceChannelInput {
    id: String,
    name: String,
    #[allow(dead_code)]
    topic: String,
    secret: vwf_nat::channel::ChannelSecret,
}

struct CachedChannel {
    id: String,
    name: String,
    cipher: vwf_nat::channel::ChannelCipher,
}

struct CachedPresenceConfig {
    raw_json: String,
    user_id: String,
    device_id: String,
    signal_url: String,
    channels: Vec<CachedChannel>,
}

static PRESENCE_CACHE: Mutex<Option<Arc<CachedPresenceConfig>>> = Mutex::new(None);

fn load_presence_config(config_json: &str) -> Option<Arc<CachedPresenceConfig>> {
    if let Some(cached) = PRESENCE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && cached.raw_json == config_json
    {
        return Some(Arc::clone(cached));
    }
    let parsed: PresenceConfigInput = serde_json::from_str(config_json).ok()?;
    let signal_url = {
        let trimmed = parsed.signal_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            vwf_nat::mailbox::DEFAULT_URL.to_string()
        } else {
            trimmed.to_string()
        }
    };
    let channels = parsed
        .channels
        .into_iter()
        .map(|c| CachedChannel {
            id: c.id,
            name: c.name,
            cipher: vwf_nat::channel::ChannelCipher::new(&c.secret),
        })
        .collect();
    let cached = Arc::new(CachedPresenceConfig {
        raw_json: config_json.to_string(),
        user_id: parsed.user_id,
        device_id: parsed.device_id,
        signal_url,
        channels,
    });
    *PRESENCE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&cached));
    Some(cached)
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
    let Some(config) = load_presence_config(config_json) else {
        return PresenceVerdict::Ignore;
    };
    let Some(ch) = config.channels.iter().find(|c| c.cipher.topic() == topic) else {
        return PresenceVerdict::Ignore;
    };
    let Ok(env) = ch.cipher.open(wire) else {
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
                let now_ms =
                    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                        as u64;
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
    catch_unwind(AssertUnwindSafe(|| {
        let json = match (
            read_jstring(&mut env, &config_json),
            read_jstring(&mut env, &topic),
            read_jstring(&mut env, &wire),
        ) {
            (Some(cfg), Some(top), Some(msg)) => {
                let verdict = inspect_envelope(&cfg, &top, &msg);
                serde_json::to_string(&verdict).unwrap_or_else(|_| r#"{"kind":"ignore"}"#.into())
            }
            _ => r#"{"kind":"ignore"}"#.into(),
        };
        match env.new_string(json) {
            Ok(s) => s.into_raw(),
            Err(_) => {
                clear_jni_exception(&env);
                std::ptr::null_mut()
            }
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Отправляет `CallDecline` напрямую из фонового `PresenceService` (кнопка
/// «Отклонить» на экране блокировки без запуска `MainActivity`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_addfsw_poigrulkiny_PresenceService_nativeDeclineChannelCall<
    'local,
>(
    mut env: jni::JNIEnv<'local>,
    _this: jni::objects::JObject<'local>,
    config_json: jni::objects::JString<'local>,
    channel_id: jni::objects::JString<'local>,
    call_id: jni::sys::jlong,
) -> jni::sys::jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| -> bool {
        if call_id <= 0 {
            return false;
        }
        let (Some(cfg), Some(ch_id)) =
            (read_jstring(&mut env, &config_json), read_jstring(&mut env, &channel_id))
        else {
            return false;
        };
        let Some(config) = load_presence_config(&cfg) else {
            return false;
        };
        let Some(ch) = config.channels.iter().find(|c| c.id == ch_id) else {
            return false;
        };
        let now_ms =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let envelope = vwf_nat::channel::ChannelEnvelope::new(
            config.user_id.clone(),
            config.device_id.clone(),
            String::new(),
            String::new(),
            now_ms,
            vwf_nat::channel::ChannelPayload::CallDecline { call_id: call_id as u64 },
        );
        let Ok(wire) = ch.cipher.seal(&envelope) else {
            return false;
        };
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return false;
        };
        let url = format!("{}/{}", config.signal_url, ch.cipher.topic());
        rt.block_on(async move {
            let client = vwf_nat::http_client_ephemeral()?;
            let response = client
                .post(url)
                .header(reqwest::header::CONNECTION, "close")
                .body(wire)
                .timeout(Duration::from_secs(10))
                .send()
                .await?;
            anyhow::ensure!(response.status().is_success(), "HTTP {}", response.status());
            Ok::<(), anyhow::Error>(())
        })
        .is_ok()
    }))
    .unwrap_or(false);
    if ok { jni::sys::JNI_TRUE } else { jni::sys::JNI_FALSE }
}
