pub fn build_desktop_bridge_script(
    http_base_url: &str,
    ws_base_url: &str,
    bootstrap_token: &str,
    system_locale: &str,
    app_version: &str,
) -> String {
    let platform = if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };

    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        "other"
    };

    let config_json = serde_json::json!({
        "platform": platform,
        "arch": arch,
        "httpBaseUrl": http_base_url,
        "wsBaseUrl": ws_base_url,
        "bootstrapToken": bootstrap_token,
        "systemLocale": system_locale,
        "appVersion": app_version,
    })
    .to_string();

    format!(
        r##"(function () {{
  if (window.desktopBridge) return;
  const CFG = {config_json};

  function invoke(cmd, args) {{
    if (window.__TAURI__ && window.__TAURI__.core && typeof window.__TAURI__.core.invoke === "function") {{
      return window.__TAURI__.core.invoke(cmd, args);
    }}
    if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === "function") {{
      return window.__TAURI_INTERNALS__.invoke(cmd, args);
    }}
    return Promise.reject(new Error("Tauri IPC is unavailable"));
  }}

  const noop = () => {{}};
  const noopUnsub = () => noop;
  const disabledUpdateState = {{
    enabled: false,
    status: "disabled",
    channel: "latest",
    currentVersion: CFG.appVersion,
    hostArch: CFG.arch,
    appArch: CFG.arch,
    runningUnderArm64Translation: false,
    availableVersion: null,
    downloadedVersion: null,
    releaseNotes: [],
    omittedReleaseCount: 0,
    downloadPercent: null,
    checkedAt: null,
    message: null,
    errorContext: null,
    canRetry: false,
  }};
  const localOnlyExposureState = {{
    mode: "local-only",
    tailscaleServeEnabled: false,
    tailscaleServeAvailable: false,
    tailscaleServeError: null,
    advertisedEndpoints: [],
  }};
  const disabledWslState = {{
    available: false,
    enabled: false,
    only: false,
    selectedDistro: null,
    distros: [],
  }};
  const disabledCliCommandState = {{
    supported: false,
    installed: false,
    inPath: false,
    commandPath: null,
    message: null,
  }};

  let bearerTokenPromise = null;

  async function exchangeBearerToken() {{
    const body = new URLSearchParams({{
      grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
      subject_token: CFG.bootstrapToken,
      subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
      requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
      client_label: "rs3code Desktop",
      client_device_type: "desktop",
    }});
    const response = await fetch(CFG.httpBaseUrl + "/oauth/token", {{
      method: "POST",
      headers: {{ "Content-Type": "application/x-www-form-urlencoded" }},
      body: body.toString(),
    }});
    if (!response.ok) {{
      throw new Error("Failed to exchange desktop bootstrap token: HTTP " + response.status);
    }}
    const payload = await response.json();
    if (!payload || typeof payload.access_token !== "string" || payload.access_token.length === 0) {{
      throw new Error("Token exchange response missing access_token");
    }}
    return payload.access_token;
  }}

  window.desktopBridge = {{
    isCustomFrontend: () => false,
    restoreBundledFrontend: () => Promise.resolve(),
    chooseCustomFrontend: () => Promise.resolve(),
    connectConfig: null,
    getAppBranding: () => ({{
      baseName: "rs3code",
      stageLabel: "Dev",
      displayName: "rs3code",
    }}),
    getDatabaseMigrationProgress: () => Promise.resolve(null),
    getRelayTelemetryEnabled: () => false,
    getPathForFile: (file) => (file && typeof file.path === "string" ? file.path : ""),
    getClientPlatform: () => CFG.platform,
    restartAudioService: () => Promise.resolve(false),
    setNotificationBadge: () => Promise.resolve(),
    onNotificationBadgeClear: noopUnsub,
    onTrackpadScrollBegin: noopUnsub,
    onTrackpadScrollEnd: noopUnsub,
    revealWindow: () => invoke("reveal_window"),
    allowThreadPopout: () => Promise.resolve(),
    revealThreadPopout: () => Promise.resolve(),
    getSystemLocale: () => CFG.systemLocale,
    getPreferredSystemLanguages: () => [CFG.systemLocale],
    getPrimaryPasteEnabled: () => true,
    getLocalEnvironmentBootstraps: () => [
      {{
        id: "primary",
        label: "Local",
        httpBaseUrl: CFG.httpBaseUrl,
        wsBaseUrl: CFG.wsBaseUrl,
        bootstrapToken: CFG.bootstrapToken,
      }},
    ],
    getLocalEnvironmentEnabled: () => true,
    setLocalEnvironmentEnabled: () => Promise.resolve(),
    getHostEnvironmentId: () => Promise.resolve("primary"),
    getLocalEnvironmentBearerToken: () => {{
      if (!bearerTokenPromise) {{
        bearerTokenPromise = exchangeBearerToken().catch((err) => {{
          bearerTokenPromise = null;
          throw err;
        }});
      }}
      return bearerTokenPromise;
    }},
    getClientSettings: () => invoke("get_client_settings"),
    setClientSettings: (settings) => invoke("set_client_settings", {{ settings }}),
    getConnectionCatalog: () => Promise.resolve(null),
    setConnectionCatalog: () => Promise.resolve(false),
    discoverSshHosts: () => invoke("ssh_discover_hosts"),
    resolveSshHost: (host) => invoke("ssh_resolve_host", {{ host }}),
    requestSnapShotPermissions: () => Promise.resolve(),
    getSnapShotState: () => invoke("snapshot_get_state"),
    setupSnapShot: () => invoke("snapshot_get_state"),
    captureSnapShot: () => invoke("snapshot_capture"),
    previewSnapShotConfig: () => Promise.resolve(null),
    applySnapShotConfig: () => Promise.resolve({{ backupPath: null, warning: null }}),
    checkSnapShotShortcut: () => Promise.resolve({{ available: false, message: null }}),
    setSnapShotShortcutSuppressed: () => Promise.resolve(),
    listPendingSnapShots: () => invoke("snapshot_list_pending"),
    readSnapShot: (id) => invoke("snapshot_read", {{ id }}),
    setSnapShotAnimationDestination: () => Promise.resolve(),
    dismissSnapShotAnimation: () => Promise.resolve(),
    acknowledgeSnapShot: (id) => invoke("snapshot_acknowledge", {{ id }}),
    ensureSshEnvironment: (input) =>
      invoke("ssh_ensure_tunnel", {{
        host: typeof input === "string" ? input : (input && input.host) || "",
        remotePort: (input && input.remotePort) || 3773,
      }}),
    releaseSshTunnelClaim: (id) => invoke("ssh_release_tunnel", {{ id: String(id || "") }}),
    disconnectSshEnvironment: () => invoke("ssh_disconnect_all"),
    fetchSshEnvironmentDescriptor: () => Promise.reject(new Error("SSH is not implemented in rs3code Phase 0")),
    bootstrapSshBearerSession: () => Promise.reject(new Error("SSH is not implemented in rs3code Phase 0")),
    fetchSshSessionState: () => Promise.reject(new Error("SSH is not implemented in rs3code Phase 0")),
    onSshPasswordPrompt: noopUnsub,
    onSshPasswordPromptSettled: noopUnsub,
    resolveSshPasswordPrompt: () => Promise.resolve(),
    getServerExposureState: () => Promise.resolve(localOnlyExposureState),
    setServerExposureMode: () => Promise.resolve(localOnlyExposureState),
    setTailscaleServeEnabled: () => Promise.resolve(localOnlyExposureState),
    getAdvertisedEndpoints: () => Promise.resolve([]),
    getWslState: () => Promise.resolve(disabledWslState),
    setWslBackendEnabled: () => Promise.resolve(disabledWslState),
    setWslDistro: () => Promise.resolve(disabledWslState),
    setWslOnly: () => Promise.resolve(disabledWslState),
    pickFolder: (options) => invoke("pick_folder", {{ options: options || null }}),
    toLocalBackendPath: (_backendId, windowsPath) => Promise.resolve(windowsPath),
    pickProjectFavicon: () => Promise.resolve(null),
    pickThemeFiles: () => Promise.resolve(null),
    setTheme: (theme) => invoke("set_theme", {{ theme }}),
    showContextMenu: () => Promise.resolve(null),
    receiveProviderAuthCallback: () =>
      Promise.reject(new Error("Provider auth callback is not implemented in rs3code Phase 0")),
    cancelProviderAuthCallback: () => Promise.resolve(),
    startFileDrag: () => Promise.resolve(false),
    openExternal: (url) => invoke("open_external", {{ url }}),
    readMedia: () => Promise.resolve(null),
    writeClipboardPng: () => Promise.resolve(),
    openSystemSettings: () => Promise.resolve(false),
    checkSystemPermission: () => Promise.resolve(false),
    probeRemoteEditors: () => Promise.resolve([]),
    pasteAsText: () => Promise.resolve(),
    onMenuAction: (listener) => {{
      if (typeof listener !== "function") return noop;
      let active = true;
      let unlistenFn = null;
      const ev = window.__TAURI__ && window.__TAURI__.event;
      if (ev && typeof ev.listen === "function") {{
        ev.listen("menu-action", (event) => {{
          if (active && event && typeof event.payload === "string") {{
            listener(event.payload);
          }}
        }}).then((fn) => {{
          if (active) unlistenFn = fn;
          else fn();
        }}).catch(noop);
      }}
      return () => {{
        active = false;
        if (unlistenFn) unlistenFn();
      }};
    }},
    onSnapShotEvent: noopUnsub,
    onQuitShortcut: noopUnsub,
    getWindowFullscreenState: () => false,
    onWindowFullscreenStateChange: noopUnsub,
    getWindowZoomFactor: () => 1,
    getUpdateState: () => invoke("update_get_state"),
    setUpdateChannel: (channel) => invoke("update_set_channel", {{ channel: String(channel || "latest") }}),
    checkForUpdate: () => invoke("update_check"),
    downloadUpdate: () => invoke("update_download"),
    installUpdate: () => invoke("update_install"),
    onUpdateState: (listener) => {{
      if (typeof listener !== "function") return noop;
      let active = true;
      let unlistenFn = null;
      const ev = window.__TAURI__ && window.__TAURI__.event;
      if (ev && typeof ev.listen === "function") {{
        ev.listen("update-state", (event) => {{
          if (active && event && event.payload) {{
            listener(event.payload);
          }}
        }}).then((fn) => {{
          if (active) unlistenFn = fn;
          else fn();
        }}).catch(noop);
      }}
      return () => {{
        active = false;
        if (unlistenFn) unlistenFn();
      }};
    }},
    cliCommand: {{
      getState: () => Promise.resolve(disabledCliCommandState),
      install: () => Promise.resolve(disabledCliCommandState),
      uninstall: () => Promise.resolve(disabledCliCommandState),
      addToPath: () => Promise.resolve(disabledCliCommandState),
    }},
    webLinks: {{
      setReady: () => Promise.resolve(),
      onOpen: noopUnsub,
    }},
    appActivation: {{
      setReady: () => Promise.resolve(),
      complete: () => Promise.resolve(),
      onRequest: noopUnsub,
    }},
    preview: {{
      setForwardedShortcuts: () => Promise.resolve(),
      createTab: () => Promise.resolve(),
      closeTab: () => invoke("preview_close"),
      registerWebview: () => Promise.resolve(),
      navigate: (arg1, arg2) => {{
        const url = typeof arg2 === "string" ? arg2 : (typeof arg1 === "string" ? arg1 : (arg1 && arg1.url) || "");
        return invoke("preview_navigate", {{ url: String(url) }});
      }},
      goBack: () => Promise.resolve(),
      goForward: () => Promise.resolve(),
      refresh: () => Promise.resolve(),
      stopLoading: () => Promise.resolve(),
      zoomIn: () => Promise.resolve(),
      zoomOut: () => Promise.resolve(),
      resetZoom: () => Promise.resolve(),
      setZoomFactor: () => Promise.resolve(),
      hardReload: () => Promise.resolve(),
      setColorScheme: () => Promise.resolve(),
      findInPage: () => Promise.resolve({{ requestId: 0, activeMatchOrdinal: 0, matches: 0, finalUpdate: true }}),
      stopFindInPage: () => Promise.resolve(),
      openDevTools: () => Promise.resolve(),
      inspectElement: () => Promise.resolve(),
      pickElement: () => Promise.resolve(null),
      cancelPickElement: () => Promise.resolve(),
      captureSelection: () => Promise.resolve(null),
      listBrowserImportSources: () => Promise.resolve([]),
      importBrowserData: () => Promise.reject(new Error("Browser import is not implemented in rs3code Phase 0")),
      onEvent: noopUnsub,
      onSelectionCaptured: noopUnsub,
      onAnnotationVoiceEvent: noopUnsub,
      setAnnotationVoiceState: () => Promise.resolve(),
      setBounds: (arg1, arg2) => {{
        const bounds = arg2 && typeof arg2 === "object" ? arg2 : arg1;
        return invoke("preview_set_bounds", {{ bounds }});
      }},
      hide: () => invoke("preview_hide"),
      // Safe no-ops for preview features the Tauri shell does not provide yet.
      setAudioMuted: () => Promise.resolve(),
      setShown: () => Promise.resolve(),
      setCaptureDrawn: () => Promise.resolve(),
      clearCookies: () => Promise.resolve(),
      clearCache: () => Promise.resolve(),
      getPreviewConfig: () => Promise.resolve({{ partition: "", webPreferences: "", preloadUrl: null }}),
      onTunnelAccessRequest: noopUnsub,
      resolveTunnelAccess: () => Promise.resolve(),
      forwardPort: () => Promise.reject(new Error("Port forwarding is not available in the desktop shell")),
      stopPortForward: () => Promise.resolve(),
      listPortForwards: () => Promise.resolve([]),
      sharesLoopback: () => Promise.resolve(false),
      onPortForwards: noopUnsub,
      importBrowserCookies: () => Promise.reject(new Error("Browser import is not available in the desktop shell")),
      setAnnotationTheme: () => Promise.resolve(),
      setAnnotationSendEnabled: () => Promise.resolve(),
      annotationVoice: {{
        onEvent: noopUnsub,
        update: () => Promise.resolve(),
      }},
      captureScreenshot: () => Promise.resolve(null),
      revealArtifact: () => Promise.resolve(),
      copyArtifactToClipboard: () => Promise.resolve(),
      readArtifact: () => Promise.resolve(new Uint8Array(0)),
      pictureInPicture: {{
        open: () => Promise.resolve(),
        close: () => Promise.resolve(),
      }},
      recording: {{
        onInput: noopUnsub,
        startScreencast: () => Promise.resolve(),
        stopScreencast: () => Promise.resolve(),
        save: () => Promise.resolve(null),
      }},
      onStateChange: noopUnsub,
      onPointerEvent: noopUnsub,
      onOpenLink: noopUnsub,
      onFindResult: noopUnsub,
    }},
  }};

  if (CFG.platform === "win32") {{
    function installWindowsTitlebarOverlay() {{
      const root = document.documentElement;
      if (!root) return;
      root.classList.add("wco", "rs3-frameless");

      if (!document.getElementById("rs3-wco-style")) {{
        const style = document.createElement("style");
        style.id = "rs3-wco-style";
        style.textContent = [
          "html.rs3-frameless {{",
          "  --native-titlebar-height: 40px !important;",
          "  --workspace-topbar-height: 40px !important;",
          "  --workspace-controls-top: 0px !important;",
          "  --workspace-controls-right: 144px !important;",
          "  --workspace-native-controls-inset: 144px !important;",
          "}}",
          "#rs3-window-controls {{",
          "  position: fixed;",
          "  top: 0;",
          "  right: 0;",
          "  z-index: 2147483647;",
          "  display: flex;",
          "  align-items: stretch;",
          "  height: var(--workspace-topbar-height, 40px);",
          "  width: 138px;",
          "  pointer-events: auto;",
          "  -webkit-app-region: no-drag;",
          "  user-select: none;",
          "  color: var(--muted-foreground, rgba(255, 255, 255, 0.72));",
          "}}",
          "#rs3-window-controls button {{",
          "  appearance: none;",
          "  border: 0;",
          "  margin: 0;",
          "  padding: 0;",
          "  width: 46px;",
          "  height: 100%;",
          "  display: flex;",
          "  align-items: center;",
          "  justify-content: center;",
          "  background: transparent;",
          "  color: inherit;",
          "  cursor: default;",
          "  outline: none;",
          "  transition: background-color 110ms ease, color 110ms ease;",
          "}}",
          "#rs3-window-controls button:hover {{",
          "  background: color-mix(in srgb, var(--foreground, #ffffff) 8%, transparent);",
          "  color: var(--foreground, #ffffff);",
          "}}",
          "#rs3-window-controls button:active {{",
          "  background: color-mix(in srgb, var(--foreground, #ffffff) 12%, transparent);",
          "}}",
          "#rs3-window-controls button[data-action='close']:hover {{",
          "  background: #c42b1c;",
          "  color: #ffffff;",
          "}}",
          "#rs3-window-controls button[data-action='close']:active {{",
          "  background: #b02619;",
          "  color: #ffffff;",
          "}}",
          "#rs3-window-controls svg {{",
          "  width: 10px;",
          "  height: 10px;",
          "  stroke: currentColor;",
          "  stroke-width: 1;",
          "  stroke-linecap: round;",
          "  stroke-linejoin: round;",
          "  fill: none;",
          "}}",
        ].join("\n");
        (document.head || root).appendChild(style);
      }}

      if (!document.body || document.getElementById("rs3-window-controls")) return;

      const bar = document.createElement("div");
      bar.id = "rs3-window-controls";
      bar.setAttribute("aria-label", "Window controls");
      bar.innerHTML =
        '<button type="button" data-action="minimize" aria-label="Minimize" title="Minimize">' +
        '<svg viewBox="0 0 10 10"><path d="M0.5 5h9"/></svg>' +
        '</button>' +
        '<button type="button" data-action="maximize" aria-label="Maximize" title="Maximize">' +
        '<svg viewBox="0 0 10 10"><rect x="1" y="1" width="8" height="8" rx="0.75"/></svg>' +
        '</button>' +
        '<button type="button" data-action="close" aria-label="Close" title="Close">' +
        '<svg viewBox="0 0 10 10"><path d="M1 1l8 8M9 1L1 9"/></svg>' +
        '</button>';

      const maxBtn = bar.querySelector("button[data-action='maximize']");
      function syncMaxIcon() {{
        if (!maxBtn) return;
        invoke("window_is_maximized").then((maximized) => {{
          if (maximized) {{
            maxBtn.setAttribute("aria-label", "Restore");
            maxBtn.setAttribute("title", "Restore");
            maxBtn.innerHTML =
              '<svg viewBox="0 0 10 10"><path d="M2.5 2.5V1.5c0-.3.2-.5.5-.5h5.5c.3 0 .5.2.5.5V7c0 .3-.2.5-.5.5h-1"/><rect x="1" y="2.5" width="6.5" height="6.5" rx="0.75"/></svg>';
          }} else {{
            maxBtn.setAttribute("aria-label", "Maximize");
            maxBtn.setAttribute("title", "Maximize");
            maxBtn.innerHTML =
              '<svg viewBox="0 0 10 10"><rect x="1" y="1" width="8" height="8" rx="0.75"/></svg>';
          }}
        }}).catch(noop);
      }}

      bar.addEventListener("click", (event) => {{
        const btn = event.target && event.target.closest("button[data-action]");
        if (!btn) return;
        const action = btn.getAttribute("data-action");
        if (action === "minimize") invoke("window_minimize").catch(noop);
        else if (action === "maximize") invoke("window_toggle_maximize").then(syncMaxIcon).catch(noop);
        else if (action === "close") invoke("window_close").catch(noop);
      }});

      document.body.appendChild(bar);
      syncMaxIcon();
      window.addEventListener("resize", syncMaxIcon);

      const INTERACTIVE_SELECTOR =
        "button, input, textarea, select, a, [role='button'], [role='tab'], [contenteditable], #rs3-window-controls, [data-workspace-titlebar-controls]";

      function isDragTarget(target) {{
        if (!target || typeof target.closest !== "function") return false;
        const dragHost = target.closest(".drag-region, [data-chat-header]");
        if (!dragHost) return false;
        if (target.closest(INTERACTIVE_SELECTOR)) return false;
        let node = target;
        while (node && node !== dragHost) {{
          if (node.getAttribute && node.getAttribute("style")?.includes("no-drag")) return false;
          const style = window.getComputedStyle(node);
          if (style && style.webkitAppRegion === "no-drag") return false;
          node = node.parentElement;
        }}
        return true;
      }}

      document.addEventListener(
        "mousedown",
        (event) => {{
          if (event.button !== 0 || event.detail > 1) return;
          if (!isDragTarget(event.target)) return;
          invoke("window_start_dragging").catch(noop);
        }},
        true,
      );

      document.addEventListener(
        "dblclick",
        (event) => {{
          if (event.button !== 0) return;
          if (!isDragTarget(event.target)) return;
          invoke("window_toggle_maximize").then(syncMaxIcon).catch(noop);
        }},
        true,
      );
    }}

    if (document.readyState === "loading") {{
      document.addEventListener("DOMContentLoaded", installWindowsTitlebarOverlay, {{ once: true }});
    }} else {{
      installWindowsTitlebarOverlay();
    }}
  }}
}})();
"##
    )
}
