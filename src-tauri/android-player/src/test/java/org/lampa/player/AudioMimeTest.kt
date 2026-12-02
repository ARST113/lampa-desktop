package org.lampa.player

import org.junit.Assert.assertEquals
import org.junit.Test

class AudioMimeTest {
    @Test
    fun mapsExternalDolbyAliasesToFfmpegMimeTypes() {
        assertEquals("audio/vnd.dts", canonicalAudioMime("audio/dts"))
        assertEquals("audio/vnd.dts", canonicalAudioMime("AUDIO/DTS"))
        assertEquals("audio/true-hd", canonicalAudioMime("audio/truehd"))
    }

    @Test
    fun preservesCanonicalAndUnrelatedMimeTypes() {
        for (mime in listOf("audio/vnd.dts", "audio/vnd.dts.hd", "audio/true-hd", "audio/ac3")) {
            assertEquals(mime, canonicalAudioMime(mime))
        }
    }
}
