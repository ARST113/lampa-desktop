(function (root) {
  "use strict";

  // This script is injected only by the desktop Tauri shell.
  if (!/^https?:$/.test(root.location.protocol) || root.location.hostname === "tauri.localhost") return;
  const keys = ["player", "player_iptv", "player_torrent"];
  const defaults = root.app_init_defaults || (root.app_init_defaults = {});
  for (const key of keys) {
    defaults[key] = "inner";
    try { root.localStorage.setItem(key, "inner"); } catch { /* unavailable storage */ }
  }

  function openAddress() {
    return root.__TAURI__.core.invoke("app_open_address_editor").catch((error) => {
      root.Lampa?.Noty?.show?.(String(error?.message || error));
    });
  }

  // Keep the address editor accessible without a native menu, including fullscreen.
  root.addEventListener("keydown", (event) => {
    if (event.ctrlKey && event.shiftKey && event.code === "KeyL" && !event.repeat) {
      event.preventDefault();
      void openAddress();
    }
  }, true);

  function styleLegacySettings() {
    if (root.document.getElementById("tauri-native-settings-style")) return;
    const style = root.document.createElement("style");
    style.id = "tauri-native-settings-style";
    style.textContent = `[data-name="player_find"], [data-name="player_nw_path"],
      [data-name="player_nw"], [data-name="infuse_launch_mode"],
      [data-name="app_settings_lampaUrl"] { display: none !important; }`;
    (root.document.head || root.document.documentElement).appendChild(style);
  }

  function enforceNative(L) {
    const label = "Встроенный плеер Lampa (MPV)";
    for (const key of keys) {
      const current = L.Params.values?.[key];
      if (!current || Object.keys(current).length !== 1 || current.inner !== label) {
        L.Params.select(key, { inner: label }, "inner");
      }
      if (L.Storage.get(key) !== "inner") L.Storage.set(key, "inner");
    }
  }

  let installed = false;
  function install() {
    const L = root.Lampa;
    if (!L?.SettingsApi?.addComponent || !L.SettingsApi.addParam ||
        !L.Params?.select || !L.Storage || !L.Listener?.follow) return false;
    if (installed) return true;
    installed = true;
    styleLegacySettings();
    enforceNative(L);
    L.SettingsApi.addComponent({
      component: "tauri_desktop_app",
      name: "Приложение Lampa",
      icon: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="13" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><path d="M8 21h8m-4-4v4" fill="none" stroke="currentColor" stroke-width="2"/></svg>',
      before: "account",
    });
    L.SettingsApi.addParam({
      component: "tauri_desktop_app",
      param: { name: "tauri_lampa_address", type: "button" },
      field: { name: "Адрес сервера Lampa", description: "Изменить адрес веб-интерфейса Lampa / Lampac" },
      onChange: openAddress,
      onRender(element) {
        root.electronAPI.store.get("lampaUrl").then((url) => {
          if (typeof url === "string") element.find(".settings-param__descr").text(url);
        }).catch(() => {});
      },
    });
    L.Listener.follow("app", (event) => {
      if (event.type === "ready") enforceNative(L);
    });
    L.Settings?.listener?.follow?.("open", () => enforceNative(L));
    L.Settings?.listener?.follow?.("component", () => enforceNative(L));
    L.Storage.listener?.follow?.("change", (event) => {
      if (keys.includes(event.name) && L.Storage.get(event.name) !== "inner") {
        L.Storage.set(event.name, "inner");
      }
    });
    return true;
  }

  function waitForLampa() {
    if (install()) return;
    if (Date.now() < deadline) root.setTimeout(waitForLampa, 100);
  }
  const deadline = Date.now() + 60000;
  waitForLampa();
})(window);
