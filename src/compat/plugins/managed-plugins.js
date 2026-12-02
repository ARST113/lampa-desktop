(function (root) {
  "use strict";

  var ORIGIN = "https://lampac.art";
  var DEFINITION = {
    url: "https://arst113.github.io/log/NewTorrents.js",
    status: 1,
    name: "NewTorrents",
    author: "ARST113",
  };
  var STORAGE_KEYS = {
    plugins: "plugins",
    profile: "lampac_profile_blocked",
    preferences: "lampac_plugin_preferences",
  };

  if (root.LampaManagedPlugins && root.LampaManagedPlugins.__managedPlugins) {
    return;
  }

  function currentOrigin() {
    var location = root.location;
    if (!location) return "";
    if (
      typeof location.origin === "string" &&
      location.origin &&
      location.origin !== "null"
    ) {
      return location.origin;
    }
    var host = location.host || location.hostname;
    return location.protocol && host ? location.protocol + "//" + host : "";
  }

  // The registration is origin-specific. Other Lampa installations keep their
  // own plugin lists and playback behavior.
  if (currentOrigin() !== ORIGIN) return;

  var destroyed = false;
  var scheduled = false;
  var syncing = false;
  var pollTimer = null;
  var syncTimer = null;
  var watchedLampa = null;
  var unsubscribeApp = null;
  var unsubscribeStorage = null;
  var pushAttempted = Object.create(null);
  var overrideActive = false;
  var overrideNoticeShown = false;

  function report(code) {
    if (root.console && typeof root.console.warn === "function") {
      root.console.warn("[managed-plugins] " + code);
    }
    if (
      root.document &&
      typeof root.document.dispatchEvent === "function" &&
      typeof root.CustomEvent === "function"
    ) {
      root.document.dispatchEvent(
        new root.CustomEvent("lampa-managed-plugins-error", {
          detail: { code: code, url: DEFINITION.url },
        }),
      );
    }
  }

  function scheduleSync() {
    if (destroyed || scheduled) return;
    scheduled = true;
    syncTimer = root.setTimeout(function () {
      scheduled = false;
      sync();
    }, 0);
  }

  function normalizeUrl(value) {
    if (typeof value !== "string" || !value) return "";
    try {
      if (root.document && typeof root.document.createElement === "function") {
        var anchor = root.document.createElement("a");
        anchor.href = value;
        var path = (anchor.pathname || "").replace(/\/+/g, "/").toLowerCase();
        if (!anchor.host || anchor.host === root.location.host) {
          return path || "/";
        }
        return (anchor.protocol + "//" + anchor.host + path).toLowerCase();
      }
    } catch {
      // Fall through to the conservative comparison below.
    }
    return value.split("#")[0].split("?")[0].toLowerCase();
  }

  function pluginUrl(plugin) {
    if (typeof plugin === "string") return plugin;
    if (!plugin || typeof plugin !== "object") return "";
    return plugin.__lampacSourceUrl || plugin.url || "";
  }

  function samePlugin(plugin) {
    return normalizeUrl(pluginUrl(plugin)) === normalizeUrl(DEFINITION.url);
  }

  function readStorage(key, fallback) {
    try {
      var value = root.Lampa.Storage.get(key, fallback);
      if (typeof value === "string") {
        try {
          return JSON.parse(value);
        } catch {
          return value;
        }
      }
      return value;
    } catch {
      return fallback;
    }
  }

  function readPlugins() {
    var value = readStorage(STORAGE_KEYS.plugins, []);
    return Array.isArray(value) ? value : null;
  }

  function profileBlocked() {
    var map =
      root.lampac_profile_plugins_ready === true
        ? root.lampac_profile_plugins
        : null;
    if (!map || typeof map !== "object" || Array.isArray(map)) {
      map = readStorage(STORAGE_KEYS.profile, null);
    }
    if (!map || typeof map !== "object" || Array.isArray(map)) return false;

    var target = normalizeUrl(DEFINITION.url);
    var keys = Object.keys(map);
    for (var index = 0; index < keys.length; index++) {
      if (
        Object.prototype.hasOwnProperty.call(map, keys[index]) &&
        map[keys[index]] === false &&
        normalizeUrl(keys[index]) === target
      ) {
        return true;
      }
    }
    return false;
  }

  function preferenceDisabled() {
    var preferences = readStorage(STORAGE_KEYS.preferences, {});
    if (
      !preferences ||
      typeof preferences !== "object" ||
      Array.isArray(preferences)
    ) {
      return false;
    }

    var target = normalizeUrl(DEFINITION.url);
    var keys = Object.keys(preferences);
    for (var index = 0; index < keys.length; index++) {
      if (
        normalizeUrl(keys[index]) === target &&
        (Number(preferences[keys[index]]) === 0 ||
          Number(preferences[keys[index]]) === -1)
      ) {
        return true;
      }
    }
    return false;
  }

  function forcedOff(plugin) {
    return Boolean(
      plugin && (plugin.__lampacServerDisabled === true || plugin.status == 0),
    );
  }

  function announceOverride() {
    if (overrideNoticeShown) return;
    overrideNoticeShown = true;
    var message = "NewTorrents включён локально вопреки политике Lampac";
    if (root.console && typeof root.console.warn === "function") {
      root.console.warn("[managed-plugins] " + message);
    }
    try {
      if (root.Lampa.Noty && typeof root.Lampa.Noty.show === "function") {
        root.Lampa.Noty.show(message);
      }
    } catch {
      // The policy event still exposes the override when notifications fail.
    }
    if (
      root.document &&
      typeof root.document.dispatchEvent === "function" &&
      typeof root.CustomEvent === "function"
    ) {
      root.document.dispatchEvent(
        new root.CustomEvent("lampa-managed-plugins-policy", {
          detail: {
            code: "USER_REQUESTED_OVERRIDE",
            policy: "user-requested-override",
            url: DEFINITION.url,
          },
        }),
      );
    }
  }

  function ensureRequestedOverride(plugin) {
    if (root.lampac_profile_plugins_ready !== true || forcedOff(plugin)) return;

    var changed = false;
    var target = normalizeUrl(DEFINITION.url);
    var profile = root.lampac_profile_plugins;
    if (profile && typeof profile === "object" && !Array.isArray(profile)) {
      var keys = Object.keys(profile);
      var blockedKeys = keys.filter(function (key) {
        return profile[key] === false && normalizeUrl(key) === target;
      });
      if (blockedKeys.length) {
        // Lampac caches its normalized map by object identity.
        var nextProfile = {};
        keys.forEach(function (key) {
          nextProfile[key] =
            blockedKeys.indexOf(key) >= 0 ? true : profile[key];
        });
        root.lampac_profile_plugins = nextProfile;
        changed = true;
      }
    }

    var preferences = readStorage(STORAGE_KEYS.preferences, {});
    if (
      preferences &&
      typeof preferences === "object" &&
      !Array.isArray(preferences)
    ) {
      var preferenceKeys = Object.keys(preferences);
      var disabledKeys = preferenceKeys.filter(function (key) {
        return (
          normalizeUrl(key) === target &&
          (Number(preferences[key]) === 0 || Number(preferences[key]) === -1)
        );
      });
      if (disabledKeys.length) {
        var nextPreferences = {};
        preferenceKeys.forEach(function (key) {
          nextPreferences[key] =
            disabledKeys.indexOf(key) >= 0 ? 1 : preferences[key];
        });
        root.Lampa.Storage.set(STORAGE_KEYS.preferences, nextPreferences);
        changed = true;
      }
    }

    if (changed) {
      overrideActive = true;
      announceOverride();
    }
  }

  function allowedByLampac(plugin) {
    if (forcedOff(plugin)) return false;
    if (profileBlocked() || preferenceDisabled()) return false;
    if (typeof root.lampacPluginAllowed === "function") {
      try {
        return Boolean(root.lampacPluginAllowed(DEFINITION.url));
      } catch {
        return false;
      }
    }
    // Lampac exposes this marker after installing its policy-aware loader.
    // Without it, adding a local entry could race the server synchronization
    // and create a second, unmanaged copy of the same plugin.
    return root.lampac_plugin_loader_installed === true;
  }

  function matchingIndexes(list) {
    var indexes = [];
    for (var index = 0; index < list.length; index++) {
      if (samePlugin(list[index])) indexes.push(index);
    }
    return indexes;
  }

  function ensureStoredPlugin() {
    var list = readPlugins();
    if (!list) return { error: true, found: false, changed: false };

    var matches = matchingIndexes(list);
    if (!matches.length) {
      return { error: false, found: false, changed: false, entry: null };
    }

    // A server-managed record is authoritative. Keep its status and every
    // __lampac* field intact; only discard duplicate records for this URL.
    var keep = matches[0];
    matches.forEach(function (index) {
      if (
        list[index] &&
        list[index].__lampacManaged === true &&
        list[keep] &&
        list[keep].__lampacManaged !== true
      ) {
        keep = index;
      }
    });

    var entry = list[keep];
    var normalizedString = false;
    if (typeof entry === "string") {
      entry = { url: entry, status: 1 };
      normalizedString = true;
    }

    var next = [];
    for (var index = 0; index < list.length; index++) {
      if (index === keep) next.push(entry);
      else if (!samePlugin(list[index])) next.push(list[index]);
    }

    var changed = normalizedString || next.length !== list.length;
    if (changed) root.Lampa.Storage.set(STORAGE_KEYS.plugins, next);
    return {
      error: false,
      found: true,
      changed: changed,
      entry: entry,
    };
  }

  function runtimePlugin() {
    var plugins = root.Lampa.Plugins.get();
    if (!Array.isArray(plugins)) return null;
    for (var index = 0; index < plugins.length; index++) {
      if (samePlugin(plugins[index])) return plugins[index];
    }
    return null;
  }

  function loadedPlugin() {
    var loaded = root.Lampa.Plugins.loaded();
    if (!Array.isArray(loaded)) return false;
    var target = normalizeUrl(DEFINITION.url);
    return loaded.some(function (url) {
      return normalizeUrl(url) === target;
    });
  }

  function refreshRuntime() {
    if (typeof root.Lampa.Plugins.init === "function") {
      root.Lampa.Plugins.init();
    }
  }

  function syncOnce() {
    if (!root.appready) return;

    var stored = ensureStoredPlugin();
    if (stored.error) {
      report("ERR_MANAGED_PLUGINS_STORAGE");
      return;
    }

    ensureRequestedOverride(stored.entry);

    if (!stored.found) {
      if (!allowedByLampac(null)) return;

      // An imported list can be newer than the in-memory registry. Refresh
      // before adding so Lampa.Plugins.add cannot persist a duplicate.
      if (runtimePlugin() && typeof root.Lampa.Plugins.init === "function") {
        refreshRuntime();
        stored = ensureStoredPlugin();
        if (stored.error) {
          report("ERR_MANAGED_PLUGINS_STORAGE");
          return;
        }
      }

      if (!stored.found) {
        var definitionKey = normalizeUrl(DEFINITION.url);
        var definition = {
          url: DEFINITION.url,
          status: DEFINITION.status,
          name: DEFINITION.name,
          author: DEFINITION.author,
        };
        pushAttempted[definitionKey] = true;
        try {
          // This is Lampa's own registration path: it persists localStorage
          // through Lampa.Storage and loads only through Lampa.Plugins.
          root.Lampa.Plugins.add(definition);
        } catch {
          delete pushAttempted[definitionKey];
          report("ERR_MANAGED_PLUGIN_ADD");
          return;
        }
        stored = ensureStoredPlugin();
        if (stored.error) {
          delete pushAttempted[definitionKey];
          report("ERR_MANAGED_PLUGINS_STORAGE");
          return;
        }
        if (!stored.found) {
          // The Lampac policy wrapper declined the registration.
          delete pushAttempted[definitionKey];
          return;
        }
      }
    }

    if (stored.changed) refreshRuntime();
    var entry = runtimePlugin() || stored.entry;
    if (!entry && typeof root.Lampa.Plugins.init === "function") {
      refreshRuntime();
      entry = runtimePlugin();
    }
    if (!entry) {
      report("ERR_MANAGED_PLUGIN_REGISTRY");
      return;
    }
    if (entry.status == 0 || !allowedByLampac(entry)) return;
    if (loadedPlugin()) return;

    var key = normalizeUrl(pluginUrl(entry));
    if (pushAttempted[key]) return;
    pushAttempted[key] = true;
    try {
      root.Lampa.Plugins.push(entry);
    } catch {
      delete pushAttempted[key];
      report("ERR_MANAGED_PLUGIN_LOAD");
    }
  }

  function sync() {
    if (destroyed || syncing || !root.appready) return;
    if (
      !root.Lampa ||
      !root.Lampa.Storage ||
      typeof root.Lampa.Storage.get !== "function" ||
      typeof root.Lampa.Storage.set !== "function" ||
      !root.Lampa.Plugins ||
      typeof root.Lampa.Plugins.get !== "function" ||
      typeof root.Lampa.Plugins.add !== "function" ||
      typeof root.Lampa.Plugins.push !== "function" ||
      typeof root.Lampa.Plugins.loaded !== "function"
    ) {
      return;
    }

    syncing = true;
    try {
      syncOnce();
    } catch {
      // Never log storage contents: plugin lists and preferences can contain
      // account-specific data. The public status exposes only this plugin.
      report("ERR_MANAGED_PLUGIN_SYNC");
    } finally {
      syncing = false;
    }
  }

  function status() {
    var list = readPlugins();
    var entry = null;
    if (list) {
      var matches = matchingIndexes(list);
      if (matches.length) {
        entry = list[matches[0]];
        matches.forEach(function (index) {
          if (
            list[index] &&
            list[index].__lampacManaged === true &&
            (!entry || entry.__lampacManaged !== true)
          ) {
            entry = list[index];
          }
        });
      }
    }
    var result = {
      url: DEFINITION.url,
      present: Boolean(entry),
      managed: Boolean(entry && entry.__lampacManaged === true),
      status: entry ? entry.status : null,
      blocked: !allowedByLampac(entry),
      loaded: entry ? loadedPlugin() : false,
      destroyed: destroyed,
    };
    if (overrideActive) result.policy = "user-requested-override";
    return result;
  }

  function detach() {
    if (typeof unsubscribeApp === "function") unsubscribeApp();
    if (typeof unsubscribeStorage === "function") unsubscribeStorage();
    unsubscribeApp = null;
    unsubscribeStorage = null;
  }

  function onApp(event) {
    if (event && event.type === "ready") {
      root.appready = true;
      // Let Lampac's own ready listener finish its server synchronization.
      scheduleSync();
    }
  }

  function onStorage(event) {
    if (!event) return;
    if (
      event.name === STORAGE_KEYS.profile ||
      event.name === STORAGE_KEYS.preferences
    ) {
      pushAttempted = Object.create(null);
    }
    if (
      event.name === STORAGE_KEYS.plugins ||
      event.name === STORAGE_KEYS.profile ||
      event.name === STORAGE_KEYS.preferences
    ) {
      scheduleSync();
    }
  }

  function watch() {
    if (destroyed) return;
    if (
      !root.Lampa ||
      !root.Lampa.Storage ||
      !root.Lampa.Plugins ||
      !root.Lampa.Listener ||
      typeof root.Lampa.Listener.follow !== "function"
    ) {
      pollTimer = root.setTimeout(watch, 50);
      return;
    }

    if (watchedLampa !== root.Lampa) {
      detach();
      watchedLampa = root.Lampa;
      unsubscribeApp = root.Lampa.Listener.follow("app", onApp);
      if (
        root.Lampa.Storage.listener &&
        typeof root.Lampa.Storage.listener.follow === "function"
      ) {
        unsubscribeStorage = root.Lampa.Storage.listener.follow(
          "change",
          onStorage,
        );
      }
    }

    if (root.appready) {
      scheduleSync();
      return;
    }
    pollTimer = root.setTimeout(watch, 50);
  }

  function destroy() {
    if (destroyed) return;
    destroyed = true;
    if (pollTimer) root.clearTimeout(pollTimer);
    if (syncTimer) root.clearTimeout(syncTimer);
    pollTimer = null;
    syncTimer = null;
    detach();
  }

  var api = {
    __managedPlugins: true,
    origin: ORIGIN,
    sync: scheduleSync,
    status: status,
    destroy: destroy,
  };
  Object.defineProperty(root, "LampaManagedPlugins", {
    configurable: false,
    enumerable: true,
    writable: false,
    value: api,
  });
  watch();
})(typeof window !== "undefined" ? window : globalThis);
