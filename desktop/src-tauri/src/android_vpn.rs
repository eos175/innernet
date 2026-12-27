//! JNI bridge between `wireguard_control::backends::embedded` and Android's
//! `InnernetVpnBridge` / `InnernetVpnService` Kotlin classes.

use jni::{
    objects::{GlobalRef, JClass, JObject, JValue},
    sys::jint,
    JNIEnv, JavaVM,
};
use std::{
    io,
    os::unix::io::RawFd,
    sync::{Arc, OnceLock},
};
use wireguard_control::backends::embedded::{
    rebind_all_sockets, set_platform_callbacks, shutdown_all, PlatformCallbacks,
};

struct AndroidVpnCallbacks {
    vm: JavaVM,
    bridge_class: GlobalRef,
}

static BRIDGE_HANDLE: OnceLock<Arc<AndroidVpnCallbacks>> = OnceLock::new();

/// Extract and clear any pending JVM exception message so ART never aborts on subsequent JNI calls.
fn take_jni_exception(env: &mut JNIEnv) -> Option<String> {
    if !env.exception_check().unwrap_or(false) {
        return None;
    }
    let exc = env.exception_occurred().ok();
    let _ = env.exception_clear();
    if let Some(throwable) = exc {
        if let Ok(msg_val) = env.call_method(&throwable, "toString", "()Ljava/lang/String;", &[]) {
            if let Ok(obj) = msg_val.l() {
                if !obj.is_null() {
                    let jstr = jni::objects::JString::from(obj);
                    let parsed: Option<String> = env.get_string(&jstr).ok().map(Into::into);
                    if let Some(s) = parsed {
                        return Some(s);
                    }
                }
            }
        }
    }
    Some("Unknown Java exception".to_string())
}

/// Open Android's native document picker via `InnernetVpnBridge.pickFileContent()`
/// and return the selected file's UTF-8 text (or `Ok(None)` if cancelled).
pub fn pick_file_content() -> io::Result<Option<String>> {
    let handle = BRIDGE_HANDLE.get().ok_or_else(|| {
        io::Error::other("Android JNI bridge not initialized yet")
    })?;

    let mut env = handle
        .vm
        .attach_current_thread()
        .map_err(|e| io::Error::other(format!("JNI attach_current_thread failed: {e}")))?;

    let cls: &JClass = handle.bridge_class.as_obj().into();
    let call_res = env.call_static_method(cls, "pickFileContent", "()Ljava/lang/String;", &[]);
    if let Some(jexc) = take_jni_exception(&mut env) {
        return Err(io::Error::other(format!("Java exception in pickFileContent: {jexc}")));
    }
    let res = call_res
        .map_err(|e| io::Error::other(format!("JNI pickFileContent failed: {e}")))?
        .l()
        .map_err(|e| io::Error::other(format!("JNI pickFileContent object failed: {e}")))?;

    if res.is_null() {
        return Ok(None);
    }

    let jstr = jni::objects::JString::from(res);
    let content: String = env
        .get_string(&jstr)
        .map_err(|e| io::Error::other(format!("JNI get_string failed: {e}")))?
        .into();
    Ok(Some(content))
}

impl PlatformCallbacks for AndroidVpnCallbacks {
    fn open_tun(
        &self,
        interface: &str,
        address: &str,
        mtu: u32,
        routes: &[String],
    ) -> io::Result<RawFd> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| io::Error::other(format!("JNI attach_current_thread failed: {e}")))?;

        let j_iface = env
            .new_string(interface)
            .map_err(|e| io::Error::other(format!("JNI new_string(interface) failed: {e}")))?;
        let j_addr = env
            .new_string(address)
            .map_err(|e| io::Error::other(format!("JNI new_string(address) failed: {e}")))?;
        let routes_joined = routes.join(",");
        let j_routes = env
            .new_string(&routes_joined)
            .map_err(|e| io::Error::other(format!("JNI new_string(routes) failed: {e}")))?;

        let cls: &JClass = self.bridge_class.as_obj().into();
        let call_res = env.call_static_method(
            cls,
            "openTun",
            "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)I",
            &[
                JValue::Object(&j_iface),
                JValue::Object(&j_addr),
                JValue::Int(mtu as jint),
                JValue::Object(&j_routes),
            ],
        );
        if let Some(jexc) = take_jni_exception(&mut env) {
            return Err(io::Error::other(format!("Java exception in openTun: {jexc}")));
        }
        let fd = call_res
            .map_err(|e| io::Error::other(format!("JNI InnernetVpnBridge.openTun failed: {e}")))?
            .i()
            .map_err(|e| io::Error::other(format!("JNI openTun return conversion failed: {e}")))?;

        if fd < 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Android VpnService permission denied or failed to establish TUN interface",
            ));
        }
        Ok(fd as RawFd)
    }

    fn protect_socket(&self, fd: RawFd) -> io::Result<()> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| io::Error::other(format!("JNI attach_current_thread failed: {e}")))?;

        let cls: &JClass = self.bridge_class.as_obj().into();
        let call_res = env.call_static_method(
            cls,
            "protectSocket",
            "(I)Z",
            &[JValue::Int(fd as jint)],
        );
        if let Some(jexc) = take_jni_exception(&mut env) {
            log::warn!("Java exception in protectSocket({}): {}", fd, jexc);
            return Ok(());
        }
        let ok = call_res
            .map_err(|e| io::Error::other(format!("JNI protectSocket failed: {e}")))?
            .z()
            .map_err(|e| io::Error::other(format!("JNI protectSocket bool failed: {e}")))?;

        if !ok {
            return Err(io::Error::other(format!(
                "VpnService.protect({fd}) returned false"
            )));
        }
        Ok(())
    }

    fn close_tun(&self, interface: &str) {
        if let Ok(mut env) = self.vm.attach_current_thread() {
            if let Ok(j_iface) = env.new_string(interface) {
                let cls: &JClass = self.bridge_class.as_obj().into();
                let _ = env.call_static_method(
                    cls,
                    "closeTun",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&j_iface)],
                );
                let _ = take_jni_exception(&mut env);
            }
        }
    }
}

/// Called from Kotlin `InnernetVpnBridge.nativeInit()` during `MainActivity.onCreate()`.
#[no_mangle]
pub extern "system" fn Java_no_tonari_innernet_desktop_InnernetVpnBridge_nativeInit(
    env: JNIEnv,
    class: JClass,
) {
    if BRIDGE_HANDLE.get().is_some() {
        return;
    }
    let vm = match env.get_java_vm() {
        Ok(vm) => vm,
        Err(e) => {
            log::error!("Failed to get JavaVM in nativeInit: {}", e);
            return;
        }
    };
    let global_cls = match env.new_global_ref(JObject::from(class)) {
        Ok(g) => g,
        Err(e) => {
            log::error!("Failed to create global ref for InnernetVpnBridge: {}", e);
            return;
        }
    };
    let callbacks = Arc::new(AndroidVpnCallbacks {
        vm,
        bridge_class: global_cls,
    });
    let _ = BRIDGE_HANDLE.set(Arc::clone(&callbacks));
    set_platform_callbacks(callbacks);
    log::info!("Android InnernetVpnBridge JNI callbacks registered");
}

/// Called from Kotlin `InnernetVpnService` when Android switches networks (WiFi <-> Cellular).
#[no_mangle]
pub extern "system" fn Java_no_tonari_innernet_desktop_InnernetVpnBridge_nativeOnNetworkChanged(
    _env: JNIEnv,
    _class: JClass,
) {
    log::info!("Android network change detected; rebinding WireGuard UDP sockets");
    rebind_all_sockets();
}

/// Called from Kotlin when the user taps "Disconnect" on the persistent VPN notification.
#[no_mangle]
pub extern "system" fn Java_no_tonari_innernet_desktop_InnernetVpnBridge_nativeStopAll(
    _env: JNIEnv,
    _class: JClass,
) {
    log::info!("Disconnect requested from Android notification; shutting down tunnels");
    shutdown_all();
}
