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
    rebind_all_sockets, set_platform_callbacks, PlatformCallbacks,
};

struct AndroidVpnCallbacks {
    vm: JavaVM,
    bridge_class: GlobalRef,
}

static CALLBACKS_INITIALIZED: OnceLock<()> = OnceLock::new();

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
        let fd = env
            .call_static_method(
                cls,
                "openTun",
                "(Ljava/lang/String;Ljava/lang/String;ILjava/lang/String;)I",
                &[
                    JValue::Object(&j_iface),
                    JValue::Object(&j_addr),
                    JValue::Int(mtu as jint),
                    JValue::Object(&j_routes),
                ],
            )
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
        let ok = env
            .call_static_method(
                cls,
                "protectSocket",
                "(I)Z",
                &[JValue::Int(fd as jint)],
            )
            .map_err(|e| io::Error::other(format!("JNI protectSocket failed: {e}")))?
            .z()
            .map_err(|e| io::Error::other(format!("JNI protectSocket bool failed: {e}")))?;

        if !ok {
            log::warn!(
                "VpnService.protect({}) returned false (VPN may not be established yet)",
                fd
            );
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
    CALLBACKS_INITIALIZED.get_or_init(|| {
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
        set_platform_callbacks(Arc::new(AndroidVpnCallbacks {
            vm,
            bridge_class: global_cls,
        }));
        log::info!("Android InnernetVpnBridge JNI callbacks registered");
    });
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
