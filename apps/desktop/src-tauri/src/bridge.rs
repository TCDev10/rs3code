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
        r#"(function () {{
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
    discoverSshHosts: () => Promise.resolve([]),
    resolveSshHost: () => Promise.reject(new Error("SSH is not implemented in rs3code Phase 0")),
    requestSnapShotPermissions: () => Promise.resolve(),
    getSnapShotState: () =>
      Promise.resolve({{
        mode: "unavailable",
        shortcut: "",
        shortcutRegistered: false,
        shortcutMessage: null,
        message: null,
      }}),
    setupSnapShot: () => Promise.resolve(),
    previewSnapShotConfig: () => Promise.resolve(null),
    applySnapShotConfig: () => Promise.resolve({{ backupPath: null, warning: null }}),
    checkSnapShotShortcut: () => Promise.resolve({{ available: false, message: null }}),
    setSnapShotShortcutSuppressed: () => Promise.resolve(),
    listPendingSnapShots: () => Promise.resolve([]),
    readSnapShot: () => Promise.reject(new Error("SnapShot is not implemented in rs3code Phase 0")),
    setSnapShotAnimationDestination: () => Promise.resolve(),
    dismissSnapShotAnimation: () => Promise.resolve(),
    acknowledgeSnapShot: () => Promise.resolve(),
    ensureSshEnvironment: () => Promise.reject(new Error("SSH is not implemented in rs3code Phase 0")),
    releaseSshTunnelClaim: () => Promise.resolve(),
    disconnectSshEnvironment: () => Promise.resolve(),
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
    getUpdateState: () => Promise.resolve(disabledUpdateState),
    setUpdateChannel: () => Promise.resolve(disabledUpdateState),
    checkForUpdate: () => Promise.resolve({{ checked: false, state: disabledUpdateState }}),
    downloadUpdate: () => Promise.resolve({{ accepted: false, state: disabledUpdateState }}),
    installUpdate: () => Promise.resolve({{ accepted: false, state: disabledUpdateState }}),
    onUpdateState: noopUnsub,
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
      closeTab: () => Promise.resolve(),
      registerWebview: () => Promise.resolve(),
      navigate: () => Promise.resolve(),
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
      setBounds: () => Promise.resolve(),
      hide: () => Promise.resolve(),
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
}})();
"#
    )
}
