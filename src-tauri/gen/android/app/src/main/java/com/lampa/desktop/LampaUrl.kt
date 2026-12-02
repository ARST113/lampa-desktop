package com.lampa.desktop

import java.net.URI
import java.net.URL

object LampaUrl {
  fun normalize(value: String?): String? {
    val trimmed = value?.trim().orEmpty()
    if (trimmed.isEmpty()) return null
    val url = runCatching { URI(trimmed).toURL() }.getOrNull() ?: return null
    val isHttp = url.protocol.equals("http", ignoreCase = true) ||
      url.protocol.equals("https", ignoreCase = true)
    if (!isHttp || url.host.isNullOrBlank() || !url.userInfo.isNullOrEmpty()) return null
    if (url.port !in -1..65535) return null
    return url.toExternalForm()
  }
}
