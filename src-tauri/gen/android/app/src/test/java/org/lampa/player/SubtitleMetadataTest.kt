package org.lampa.player

import org.junit.Assert.assertEquals
import org.junit.Test

class SubtitleMetadataTest {
    @Test
    fun preservesExternalSubtitleNameWhenLabelAndTitleAreAbsent() {
        assertEquals("Русские субтитры", subtitleDisplayName(null, null, "Русские субтитры"))
        assertEquals("Label", subtitleDisplayName(" Label ", "Title", "Name"))
        assertEquals("Title", subtitleDisplayName(" ", "Title", "Name"))
    }

    @Test
    fun infersSubtitleMimeFromRealUriPathRatherThanWholePathEquality() {
        assertEquals("text/vtt", subtitleMimeTypeFromPath("/subtitles/ru.vtt"))
        assertEquals("text/vtt", subtitleMimeTypeFromPath("/SUBS/EN.WEBVTT"))
        assertEquals("text/x-ssa", subtitleMimeTypeFromPath("/subs/film.ass"))
        assertEquals("text/x-ssa", subtitleMimeTypeFromPath("/subs/film.ssa"))
        assertEquals("application/ttml+xml", subtitleMimeTypeFromPath("/subs/film.ttml"))
        assertEquals("application/x-subrip", subtitleMimeTypeFromPath("/subs/film.ru.srt"))
    }
}
