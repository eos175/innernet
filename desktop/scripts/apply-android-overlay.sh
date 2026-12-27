#!/usr/bin/env bash
set -euo pipefail

# Applies the innernet Android VpnService overlay onto the Tauri-generated
# Android project at desktop/src-tauri/gen/android.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DESKTOP_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
ANDROID_GEN="${DESKTOP_DIR}/src-tauri/gen/android"
OVERLAY_DIR="${DESKTOP_DIR}/android-overlay"

if [ ! -d "${ANDROID_GEN}" ]; then
  echo "Error: ${ANDROID_GEN} does not exist. Run 'pnpm tauri android init' first." >&2
  exit 1
fi

PKG_PATH="app/src/main/java/no/tonari/innernet/desktop"
mkdir -p "${ANDROID_GEN}/${PKG_PATH}"
cp "${OVERLAY_DIR}/java/no/tonari/innernet/desktop/"*.kt "${ANDROID_GEN}/${PKG_PATH}/"

MANIFEST="${ANDROID_GEN}/app/src/main/AndroidManifest.xml"

# Ensure required VPN & Foreground Service permissions exist in AndroidManifest.xml.
python3 - "${MANIFEST}" <<'PY'
import sys
import xml.etree.ElementTree as ET

manifest_path = sys.argv[1]
ANDROID_NS = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", ANDROID_NS)

tree = ET.parse(manifest_path)
root = tree.getroot()

required_perms = [
    "android.permission.INTERNET",
    "android.permission.ACCESS_NETWORK_STATE",
    "android.permission.FOREGROUND_SERVICE",
    "android.permission.FOREGROUND_SERVICE_SPECIAL_USE",
    "android.permission.POST_NOTIFICATIONS",
]

existing_perms = {
    el.attrib.get(f"{{{ANDROID_NS}}}name")
    for el in root.findall("uses-permission")
}

for perm in required_perms:
    if perm not in existing_perms:
        el = ET.Element("uses-permission", {f"{{{ANDROID_NS}}}name": perm})
        root.insert(0, el)

app = root.find("application")
if app is not None:
    # Allow cleartext HTTP to the innernet coordination server inside the WireGuard tunnel.
    app.attrib[f"{{{ANDROID_NS}}}usesCleartextTraffic"] = "true"

    service_exists = any(
        el.attrib.get(f"{{{ANDROID_NS}}}name") == ".InnernetVpnService"
        for el in app.findall("service")
    )
    if not service_exists:
        svc = ET.SubElement(
            app,
            "service",
            {
                f"{{{ANDROID_NS}}}name": ".InnernetVpnService",
                f"{{{ANDROID_NS}}}permission": "android.permission.BIND_VPN_SERVICE",
                f"{{{ANDROID_NS}}}exported": "false",
                f"{{{ANDROID_NS}}}foregroundServiceType": "specialUse",
            },
        )
        intent_filter = ET.SubElement(svc, "intent-filter")
        ET.SubElement(
            intent_filter,
            "action",
            {f"{{{ANDROID_NS}}}name": "android.net.VpnService"},
        )
        ET.SubElement(
            svc,
            "property",
            {
                f"{{{ANDROID_NS}}}name": "android.app.PROPERTY_SPECIAL_USE_FGS_SUBTYPE",
                f"{{{ANDROID_NS}}}value": "wireguard_mesh_vpn",
            },
        )

tree.write(manifest_path, encoding="utf-8", xml_declaration=True)
print(f"Updated {manifest_path} with InnernetVpnService and VPN permissions.")
PY

# Keep JNI bridge and VpnService classes intact under R8/ProGuard release builds.
PROGUARD="${ANDROID_GEN}/app/proguard-rules.pro"
touch "${PROGUARD}"
if ! grep -q "InnernetVpnBridge" "${PROGUARD}"; then
  cat >> "${PROGUARD}" <<'PG'

# innernet JNI & VpnService keep rules
-keep class no.tonari.innernet.desktop.InnernetVpnBridge { *; }
-keep class no.tonari.innernet.desktop.InnernetVpnService { *; }
-keep class no.tonari.innernet.desktop.MainActivity { *; }
PG
  echo "Updated ${PROGUARD} with JNI keep rules."
fi

echo "Android overlay applied successfully."
