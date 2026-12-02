package org.lampa.player

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class PlayerSessionTest {
    @Test
    fun acceptsCurrentSessionAndRejectsPreviousGeneration() {
        val oldSession = playerSessionId(7)
        assertEquals("android-7", oldSession)
        requirePlayerSession(oldSession, 7)
        assertThrows(PlayerException::class.java) {
            requirePlayerSession(oldSession, 8)
        }
        requirePlayerSession(playerSessionId(8), 8)
    }

    @Test
    fun rejectsUnknownAndMalformedSessions() {
        for (id in listOf(null, 7, "", " ", "lampa-native-7", "android-9")) {
            assertThrows(PlayerException::class.java) {
                requirePlayerSession(id, 7)
            }
        }
    }
}
