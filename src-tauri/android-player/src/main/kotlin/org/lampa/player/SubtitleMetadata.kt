package org.lampa.player

import androidx.media3.common.Format
import androidx.media3.exoplayer.text.SubtitleDecoderFactory
import androidx.media3.extractor.text.SubtitleDecoder
import androidx.media3.extractor.text.SubtitleInputBuffer
import androidx.media3.extractor.text.SubtitleOutputBuffer
import java.util.Locale

/** Preserve the track name supplied by Lampa or an external subtitle provider. */
internal fun subtitleDisplayName(label: String?, title: String?, name: String?): String? =
    sequenceOf(label, title, name).firstOrNull { !it.isNullOrBlank() }?.trim()

/** Android Uri.path contains the full filename, not just its extension. */
internal fun subtitleMimeTypeFromPath(path: String?): String {
    val normalized = path?.lowercase(Locale.ROOT) ?: return "application/x-subrip"
    return when {
        normalized.endsWith(".vtt") || normalized.endsWith(".webvtt") -> "text/vtt"
        normalized.endsWith(".ttml") || normalized.endsWith(".xml") || normalized.endsWith(".dfxp") -> "application/ttml+xml"
        normalized.endsWith(".ssa") || normalized.endsWith(".ass") -> "text/x-ssa"
        else -> "application/x-subrip"
    }
}

/** Java-visible per-track cue offset factory used by the reference PlayerActivity. */
class LampaSubtitleDecoderFactory(
    private val offsetsUs: Map<String, Long>,
) : SubtitleDecoderFactory {
    private val delegate = SubtitleDecoderFactory.DEFAULT

    override fun supportsFormat(format: Format): Boolean = delegate.supportsFormat(format)

    override fun createDecoder(format: Format): SubtitleDecoder {
        val decoder = delegate.createDecoder(format)
        val offsetUs = offsetsUs[format.id] ?: return decoder
        return if (offsetUs == 0L) decoder else OffsetSubtitleDecoder(decoder, offsetUs)
    }
}

private class OffsetSubtitleDecoder(
    private val delegate: SubtitleDecoder,
    private val offsetUs: Long,
) : SubtitleDecoder {
    private val outputBuffer = object : SubtitleOutputBuffer() {
        override fun release() {
            currentOutput?.release()
            currentOutput = null
        }
    }
    private var currentOutput: SubtitleOutputBuffer? = null

    override fun getName(): String = delegate.name
    override fun setOutputStartTimeUs(outputStartTimeUs: Long) = delegate.setOutputStartTimeUs(outputStartTimeUs)
    override fun setPositionUs(positionUs: Long) = delegate.setPositionUs(positionUs)
    override fun dequeueInputBuffer(): SubtitleInputBuffer? = delegate.dequeueInputBuffer()
    override fun queueInputBuffer(inputBuffer: SubtitleInputBuffer) = delegate.queueInputBuffer(inputBuffer)

    override fun dequeueOutputBuffer(): SubtitleOutputBuffer? {
        val output = delegate.dequeueOutputBuffer() ?: return null
        currentOutput?.release()
        currentOutput = output
        outputBuffer.clear()
        outputBuffer.setContent(output.timeUs, output, offsetUs)
        return outputBuffer
    }

    override fun flush() = delegate.flush()

    override fun release() {
        currentOutput?.release()
        currentOutput = null
        outputBuffer.clear()
        delegate.release()
    }
}
