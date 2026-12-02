package org.lampa.player

import android.net.Uri
import org.json.JSONArray
import org.json.JSONObject
import java.net.URI
import java.util.Locale
import kotlin.math.roundToLong

internal class PlayerException(message: String) : Exception(message)

internal fun validatedThumbnailUrl(value: String): String {
    if (value.toByteArray(Charsets.UTF_8).size > 16_384 || value.any(Char::isISOControl)) {
        throw PlayerException("Thumbnail is too long or contains control characters")
    }
    val source = value.trim()
    if (source.isEmpty()) throw PlayerException("Thumbnail must be a non-empty URL")
    val uri = try {
        URI(source)
    } catch (_: Exception) {
        throw PlayerException("Thumbnail must be an absolute URL")
    }
    if (!uri.isAbsolute || uri.scheme?.lowercase(Locale.ROOT) !in setOf("http", "https") ||
        uri.host.isNullOrBlank() || uri.rawUserInfo != null
    ) {
        throw PlayerException("Thumbnail must use http or https, include a host, and omit userinfo")
    }
    return source
}

internal data class ExternalSubtitle(
    val uri: Uri,
    val mimeType: String,
    val language: String?,
    val label: String?,
    val default: Boolean,
    val offsetMs: Long?,
    val id: String,
    val externalIndex: Int,
)

internal data class PlayerConfig(
    val uri: Uri,
    val startTimeMs: Long,
    val volume: Float,
    val volumeConfigured: Boolean,
    val autoplay: Boolean,
    val speed: Float,
    val speedConfigured: Boolean,
    val repeat: Boolean,
    val title: String,
    val thumbnail: Uri?,
    val mimeType: String?,
    val userAgent: String,
    val headers: Map<String, String>,
    val rangeStart: Long?,
    val rangeEnd: Long?,
    val rangeHeader: String?,
    val subtitles: List<ExternalSubtitle>,
    val subtitlesEnabled: Boolean,
) {
    /** Headers for Media3. Range is added per DataSpec, never as a default. */
    fun mediaHeaders(): Map<String, String> = headers

    /** MediaPlayer accepts only a fixed header map, so it also gets UA/Range. */
    fun requestHeaders(): Map<String, String> = buildMap {
        putAll(headers)
        put("User-Agent", userAgent)
        rangeHeader?.let { put("Range", it) }
    }

    companion object {
        private const val MAX_HEADERS = 64
        private const val MAX_FIELD_LENGTH = 16_384
        private val ALLOWED_SCHEMES = setOf(
            "http", "https", "rtsp", "rtsps", "file", "content", "android.resource",
        )
        private val headerName = Regex("^[!#$%&'*+.^_`|~0-9A-Za-z-]+$")

        fun fromJson(value: JSONObject): PlayerConfig {
            val source = value.optNonEmptyString("url") ?: value.optNonEmptyString("uri")
                ?: throw PlayerException("Player configuration requires a non-empty string 'url' or 'uri'")
            requireSafeUrl(source, "Player URL")
            val uri = Uri.parse(source)
            if (uri.scheme.isNullOrBlank() || !ALLOWED_SCHEMES.contains(uri.scheme!!.lowercase(Locale.ROOT))) {
                throw PlayerException("Player URL must use http, https, rtsp, rtsps, file, content or android.resource")
            }

            val headersValue = value.opt("headers")
            val suppliedHeaders = if (headersValue == null || headersValue == JSONObject.NULL) {
                emptyMap()
            } else {
                val objectValue = headersValue as? JSONObject
                    ?: throw PlayerException("Player field 'headers' must be an object of strings")
                if (objectValue.length() > MAX_HEADERS) {
                    throw PlayerException("Player configuration contains too many HTTP headers")
                }
                buildMap {
                    objectValue.keys().forEach { name ->
                        val headerValue = objectValue.opt(name)
                        if (!headerName.matches(name) || headerValue !is String ||
                            headerValue.length > MAX_FIELD_LENGTH || headerValue.any(Char::isISOControl)
                        ) {
                            throw PlayerException("Invalid HTTP header '$name'")
                        }
                        put(name, headerValue)
                    }
                }
            }
            val suppliedUserAgent = suppliedHeaders.entries
                .firstOrNull { it.key.equals("User-Agent", ignoreCase = true) }?.value
            val suppliedRange = suppliedHeaders.entries
                .firstOrNull { it.key.equals("Range", ignoreCase = true) }?.value
            val headers = buildMap {
                suppliedHeaders.forEach { (name, headerValue) ->
                    if (!name.equals("User-Agent", ignoreCase = true) &&
                        !name.equals("Range", ignoreCase = true)
                    ) {
                        put(name, headerValue)
                    }
                }
                if (uri.userInfo?.contains(':') == true &&
                    suppliedHeaders.keys.none { it.equals("Authorization", ignoreCase = true) }
                ) {
                    put(
                        "Authorization",
                        "Basic " + android.util.Base64.encodeToString(
                            uri.userInfo!!.toByteArray(Charsets.UTF_8),
                            android.util.Base64.NO_WRAP,
                        )
                    )
                }
            }

            val rangeStart = value.optionalNonNegativeLong("rangeStart")
            val rangeEnd = value.optionalNonNegativeLong("rangeEnd")
            if (rangeStart != null && rangeEnd != null && rangeEnd < rangeStart) {
                throw PlayerException("Player field 'rangeEnd' must not be smaller than 'rangeStart'")
            }
            val rangeHeader = value.optNonEmptyString("range") ?: suppliedRange ?: run {
                if (rangeStart == null && rangeEnd == null) null else {
                    if (rangeStart != null && rangeEnd != null) {
                        "bytes=$rangeStart-$rangeEnd"
                    } else {
                        throw PlayerException("rangeStart and rangeEnd must be supplied together")
                    }
                }
            }
            if (rangeHeader != null && (rangeHeader.length > 256 || rangeHeader.any(Char::isISOControl))) {
                throw PlayerException("Player Range header is invalid")
            }

            val subtitles = subtitlesFromJson(value)
            val volumeConfigured = value.has("volume") && !value.isNull("volume")
            val speedConfigured = value.has("speed") && !value.isNull("speed")
            val volume = value.optionalNumber("volume", 1.0f, 0.0f, 1.0f, "volume")
            val speed = value.optionalNumber("speed", 1.0f, 0.25f, 4.0f, "speed")
            val userAgent = suppliedUserAgent
                ?: value.optNonEmptyString("userAgent")
                ?: value.optNonEmptyString("user_agent")
                ?: "Lampa-AndroidPlayer/1.0"
            if (userAgent.length > 512 || userAgent.any(Char::isISOControl)) {
                throw PlayerException("Player User-Agent is invalid")
            }
            return PlayerConfig(
                uri = uri,
                startTimeMs = value.optionalNonNegativeLong("startTimeMs") ?: 0L,
                volume = volume,
                volumeConfigured = volumeConfigured,
                autoplay = value.optBoolean("autoplay", true),
                speed = speed,
                speedConfigured = speedConfigured,
                repeat = value.optBoolean("repeat", false),
                title = value.optNonEmptyString("title")?.take(512) ?: "",
                thumbnail = value.optNonEmptyString("thumbnail")?.let {
                    Uri.parse(validatedThumbnailUrl(it))
                },
                mimeType = value.optNonEmptyString("mimeType")?.take(128),
                userAgent = userAgent,
                headers = headers,
                rangeStart = rangeStart,
                rangeEnd = rangeEnd,
                rangeHeader = rangeHeader,
                subtitles = subtitles,
                subtitlesEnabled = value.optBoolean("subtitlesEnabled", true),
            )
        }

        private fun JSONObject.optNonEmptyString(key: String): String? {
            return opt(key) as? String
        }

        private fun JSONObject.optionalNonNegativeLong(key: String): Long? {
            if (!has(key) || isNull(key)) return null
            val number = opt(key) as? Number ?: throw PlayerException("Player field '$key' must be a number")
            val double = number.toDouble()
            if (!double.isFinite() || double < 0.0 || double > Long.MAX_VALUE.toDouble()) {
                throw PlayerException("Player field '$key' must be a finite non-negative number")
            }
            return double.roundToLong()
        }

        fun subtitlesFromJson(value: JSONObject): List<ExternalSubtitle> {
            val offsetMs = value.optionalSignedLong("subtitleOffsetMs")
                ?: value.optionalSignedLong("subtitleOffset")?.let { seconds ->
                    if (seconds < Long.MIN_VALUE / 1_000L || seconds > Long.MAX_VALUE / 1_000L) {
                        throw PlayerException("Player field 'subtitleOffset' is too large")
                    }
                    seconds * 1_000L
                }
            return parseSubtitles(value, offsetMs)
        }

        private fun JSONObject.optionalSignedLong(key: String): Long? {
            if (!has(key) || isNull(key)) return null
            val number = opt(key) as? Number ?: throw PlayerException("Player field '$key' must be a number")
            val double = number.toDouble()
            if (!double.isFinite() || double < Long.MIN_VALUE.toDouble() ||
                double >= Long.MAX_VALUE.toDouble()
            ) {
                throw PlayerException("Player field '$key' is outside the supported range")
            }
            return double.roundToLong()
        }

        private fun parseSubtitles(value: JSONObject, inheritedOffsetMs: Long?): List<ExternalSubtitle> {
            val subtitleSource = value.optNonEmptyString("subtitleUrl")
                ?: value.optNonEmptyString("subtitleUri")
            val array = when {
                value.has("subtitles") && !value.isNull("subtitles") -> {
                    value.opt("subtitles") as? JSONArray
                        ?: throw PlayerException("Player field 'subtitles' must be an array")
                }
                subtitleSource != null -> JSONArray().put(
                    JSONObject().apply {
                        put("url", subtitleSource)
                        value.optNonEmptyString("subtitleLabel")?.let { put("label", it) }
                        value.optNonEmptyString("subtitleLanguage")?.let { put("language", it) }
                        value.optNonEmptyString("subtitleMimeType")?.let { put("mimeType", it) }
                    }
                )
                else -> JSONArray()
            }
            if (array.length() > 32) throw PlayerException("Player configuration contains more than 32 subtitles")
            val parsed = (0 until array.length()).map { index ->
                val item = array.opt(index)
                val objectValue = if (item is String) {
                    JSONObject().put("url", item)
                } else {
                    item as? JSONObject
                        ?: throw PlayerException("subtitles[$index] must be a URL string or an object")
                }
                val source = objectValue.optNonEmptyString("url")
                    ?: objectValue.optNonEmptyString("uri")
                    ?: throw PlayerException("subtitles[$index] requires a non-empty url")
                requireSafeUrl(source, "subtitles[$index].url")
                val uri = Uri.parse(source)
                if (uri.scheme.isNullOrBlank() || !ALLOWED_SCHEMES.contains(uri.scheme!!.lowercase(Locale.ROOT))) {
                    throw PlayerException(
                        "subtitles[$index].url must use http, https, rtsp, rtsps, file, content or android.resource",
                    )
                }
                val label = subtitleDisplayName(
                    objectValue.optNonEmptyString("label"),
                    objectValue.optNonEmptyString("title"),
                    objectValue.optNonEmptyString("name"),
                )
                val language = objectValue.optNonEmptyString("language")
                    ?: objectValue.optNonEmptyString("lang")
                    ?: uri.lastPathSegment.orEmpty().let(::inferSubtitleLanguage)
                val mimeType = objectValue.optNonEmptyString("mimeType")
                    ?: objectValue.optNonEmptyString("subtitleMimeType")
                    ?: inferSubtitleMimeType(uri)
                val default = when {
                    !objectValue.has("default") || objectValue.isNull("default") -> false
                    objectValue.opt("default") is Boolean -> objectValue.optBoolean("default")
                    else -> throw PlayerException("subtitles[$index].default must be a boolean")
                }
                ExternalSubtitle(
                    uri = uri,
                    mimeType = mimeType.take(128),
                    language = language?.take(64),
                    label = label?.take(512),
                    default = default,
                    offsetMs = objectValue.optionalSignedLong("offsetMs") ?: inheritedOffsetMs,
                    id = objectValue.optNonEmptyString("id") ?: "external:$index",
                    externalIndex = index,
                )
            }
            return if (parsed.none { it.default }) {
                parsed.mapIndexed { index, subtitle -> if (index == 0) subtitle.copy(default = true) else subtitle }
            } else {
                parsed
            }
        }

        private fun JSONObject.optionalNumber(
            key: String,
            default: Float,
            minimum: Float,
            maximum: Float,
            label: String,
        ): Float {
            if (!has(key) || isNull(key)) return default
            val number = opt(key) as? Number ?: throw PlayerException("Player field '$label' must be a number")
            val double = number.toDouble()
            if (!double.isFinite() || double < minimum || double > maximum) {
                throw PlayerException("Player field '$label' must be between $minimum and $maximum")
            }
            return double.toFloat()
        }

        private fun requireSafeUrl(value: String, label: String) {
            if (value.isEmpty() || value.length > MAX_FIELD_LENGTH || value.any(Char::isISOControl)) {
                throw PlayerException("$label is empty, too long, or contains control characters")
            }
        }

        private fun inferSubtitleMimeType(uri: Uri): String = subtitleMimeTypeFromPath(uri.path)

        private fun inferSubtitleLanguage(name: String): String? {
            val normalized = name.lowercase(Locale.ROOT)
            if (!normalized.endsWith(".srt") && !normalized.endsWith(".ass") &&
                !normalized.endsWith(".ssa") && !normalized.endsWith(".vtt") &&
                !normalized.endsWith(".ttml")
            ) return null
            val lastDot = normalized.lastIndexOf('.')
            val previousDot = normalized.lastIndexOf('.', lastDot - 1)
            if (previousDot < 0) return null
            val language = normalized.substring(previousDot + 1, lastDot)
            return language.takeIf { it.length in 2..6 && it.all(Char::isLetter) }
        }
    }
}
