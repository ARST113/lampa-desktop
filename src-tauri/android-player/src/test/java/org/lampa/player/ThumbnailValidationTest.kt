package org.lampa.player

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class ThumbnailValidationTest {
    @Test
    fun acceptsAbsoluteImagesAndPreservesSignedQuery() {
        val signed = "https://images.example.test/backdrop.jpg?token=abc&sig=def"
        assertEquals(signed, validatedThumbnailUrl(signed))
        assertEquals(
            "http://images.example.test/poster.jpg",
            validatedThumbnailUrl("http://images.example.test/poster.jpg"),
        )
    }

    @Test
    fun rejectsUnsafeOrMalformedImages() {
        for (value in listOf(
            "",
            " ",
            "/poster.jpg",
            "https://",
            "https://user:pass@images.example.test/poster.jpg",
            "file:///poster.jpg",
            "https://images.example.test/poster.jpg\n",
        )) {
            assertThrows(PlayerException::class.java) {
                validatedThumbnailUrl(value)
            }
        }
    }

    @Test
    fun enforcesUtf8ByteLimit() {
        val prefix = "https://images.example.test/"
        val exactLimit = prefix + "a".repeat(16_384 - prefix.toByteArray(Charsets.UTF_8).size)
        assertEquals(exactLimit, validatedThumbnailUrl(exactLimit))
        assertThrows(PlayerException::class.java) {
            validatedThumbnailUrl(exactLimit + "a")
        }
    }
}
