package org.lampa.player

internal fun playerSessionId(generation: Int): String = "android-$generation"

internal fun requirePlayerSession(requested: Any?, generation: Int) {
    if (requested !is String || requested.isBlank()) {
        throw PlayerException("Player command field 'sessionId' must be a non-empty string")
    }
    if (requested != playerSessionId(generation)) {
        throw PlayerException("Stale Android player session")
    }
}
