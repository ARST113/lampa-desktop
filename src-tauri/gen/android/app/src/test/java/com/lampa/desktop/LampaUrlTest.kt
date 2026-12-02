package com.lampa.desktop

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class LampaUrlTest {
  @Test
  fun acceptsHttpAndHttpsAddresses() {
    assertEquals("http://example.test/lampa", LampaUrl.normalize("http://example.test/lampa"))
    assertEquals("https://example.test/", LampaUrl.normalize("https://example.test/"))
  }

  @Test
  fun trimsSurroundingWhitespace() {
    assertEquals(
      "https://lampa.mx/",
      LampaUrl.normalize(" \thttps://lampa.mx/ \n"),
    )
  }

  @Test
  fun rejectsFileAndJavascriptAddresses() {
    assertNull(LampaUrl.normalize("file:///storage/emulated/0/lampa.html"))
    assertNull(LampaUrl.normalize("javascript:alert(1)"))
  }

  @Test
  fun rejectsAddressesWithAnEmptyHost() {
    assertNull(LampaUrl.normalize("http://"))
    assertNull(LampaUrl.normalize("https:///lampa"))
    assertNull(LampaUrl.normalize("   "))
  }

  @Test
  fun rejectsEmbeddedCredentials() {
    assertNull(LampaUrl.normalize("https://user:secret@example.test/"))
  }

  @Test
  fun rejectsInvalidPorts() {
    assertNull(LampaUrl.normalize("http://example.test:99999/"))
    assertNull(LampaUrl.normalize("https://example.test:not-a-port/"))
  }
}
