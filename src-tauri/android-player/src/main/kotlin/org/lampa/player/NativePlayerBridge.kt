package org.lampa.player

import android.content.Context
import org.json.JSONObject

/** JNI entry points implemented by src-tauri/src/player/android.rs. */
object NativePlayerBridge {
    @JvmStatic
    external fun onContext(context: Context)

    @JvmStatic
    external fun onEvent(payload: String)
}

internal object PlayerEvents {
    fun emit(generation: Int, type: String, vararg values: Pair<String, Any?>) {
        val payload = JSONObject()
        payload.put("type", type)
        payload.put("sessionId", playerSessionId(generation))
        values.forEach { (key, value) ->
            when (value) {
                null -> payload.put(key, JSONObject.NULL)
                is JSONObject -> payload.put(key, value)
                is org.json.JSONArray -> payload.put(key, value)
                else -> payload.put(key, value)
            }
        }
        try {
            NativePlayerBridge.onEvent(payload.toString())
        } catch (_: UnsatisfiedLinkError) {
            // This can occur in an isolated Android UI preview. Rust is the
            // authoritative event sink in an integrated Tauri application.
        } catch (_: IllegalStateException) {
            // Never let event delivery crash playback or the Activity.
        }
    }
}
