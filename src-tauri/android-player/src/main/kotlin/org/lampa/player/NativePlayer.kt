package org.lampa.player

import android.app.Activity
import android.app.Application
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.exoplayer.SeekParameters
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.Tracks
import androidx.media3.exoplayer.ExoPlayer
import com.brouken.player.PlayerActivity as ReferencePlayerActivity
import java.lang.ref.WeakReference
import java.util.Locale
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject

internal fun canonicalAudioMime(mimeType: String): String = when (mimeType.lowercase(Locale.ROOT)) {
    "audio/dts" -> "audio/vnd.dts"
    "audio/truehd" -> "audio/true-hd"
    else -> mimeType
}

/**
 * Process-wide JNI controller. The complete reference PlayerActivity owns the
 * only ExoPlayer instance; this object launches it, observes it and forwards
 * the existing native-player command/status/event contract.
 */
object NativePlayer : Application.ActivityLifecycleCallbacks {
    const val MAX_PAYLOAD_BYTES = 256 * 1024
    private const val COMMAND_TIMEOUT_SECONDS = 15L
    private const val TIMEUPDATE_INTERVAL_MS = 500L

    private val playbackListener = object : ReferencePlayerActivity.LampaPlaybackListener {
        override fun onPlayerCreated(player: ExoPlayer) = this@NativePlayer.onPlayerCreated(player)
        override fun onPlayerReleased(player: ExoPlayer) = this@NativePlayer.onPlayerReleased(player)
        override fun onTracksChanged(tracks: Tracks) = this@NativePlayer.onTracksChanged(tracks)
        override fun onPlaybackStateChanged(playbackState: Int) =
            this@NativePlayer.onPlaybackStateChanged(playbackState)
        override fun onIsPlayingChanged(isPlaying: Boolean) =
            this@NativePlayer.onIsPlayingChanged(isPlaying)
        override fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) =
            this@NativePlayer.onTimelineChanged(timeline, reason)
        override fun onPlayerError(error: PlaybackException) = this@NativePlayer.onPlayerError(error)
        override fun onLampaPlaybackError(error: PlaybackException, terminal: Boolean) =
            this@NativePlayer.onLampaPlaybackError(error, terminal)
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var application: Application? = null
    private var launcherActivity = WeakReference<Activity>(null)
    private var nativeActivity = WeakReference<PlayerActivity>(null)
    private var retiringActivity = WeakReference<PlayerActivity>(null)
    private var playerActivityPending = false

    private var exoPlayer: ExoPlayer? = null
    private var config: PlayerConfig? = null
    private var backend: String = "none"
    private var state: String = "idle"
    private var fullscreen: Boolean = false
    private var lifecyclePaused: Boolean = false
    private var resumeAfterLifecycle: Boolean = false
    private var generation: Int = 0
    private var readyGeneration: Int = -1
    private var lastDurationMs: Long = -1L
    private var lastTimeupdateMs: Long = 0L
    private var tickerRunning: Boolean = false
    private var cachedTracks: JSONArray = JSONArray()
    private var defaultSubtitlePending: Boolean = false
    private var selectedExternalSubtitleIndex: Int? = null
    private var subtitleSelectionPinned: Boolean = false
    private val pendingPlaybackEvents = mutableListOf<PendingPlaybackEvent>()

    private data class PendingPlaybackEvent(
        val generation: Int,
        val type: String,
        val values: List<Pair<String, Any?>>,
    )

    @Volatile
    private var snapshotJson: String = JSONObject().put("ok", true).put("state", "idle")
        .put("backend", "none").toString()

    @Volatile
    private var capabilitiesJson: String? = null

    @JvmStatic
    @Synchronized
    fun initialize(context: Context) {
        val app = context.applicationContext as? Application
        if (application == null && app != null) {
            application = app
            app.registerActivityLifecycleCallbacks(this)
        }
        (context as? Activity)?.let { launcherActivity = WeakReference(it) }
    }

    @JvmStatic
    fun command(payload: String): String {
        if (payload.toByteArray(Charsets.UTF_8).size > MAX_PAYLOAD_BYTES) {
            return failure(PlayerException("Player JSON exceeds the bridge size limit"))
        }
        return try {
            val request = JSONObject(payload)
            val operation = request.optString("op", "")
            if (operation.isBlank()) throw PlayerException("Player command requires a string 'op'")
            val result = onMain {
                // Validate on the same thread that owns generation and executes
                // commands, including when a newer play was queued first.
                if (request.has("sessionId")) {
                    requirePlayerSession(request.opt("sessionId"), generation)
                }
                execute(operation, request)
            }
            result.put("ok", true).toString()
        } catch (error: Throwable) {
            failure(error)
        }
    }

    @JvmStatic
    fun status(): String = snapshotJson

    @JvmStatic
    fun capabilities(): String {
        capabilitiesJson?.let { return it }
        // Decoder enumeration is deliberately performed on the calling JNI
        // worker, not on the UI thread.
        return try {
            buildCapabilities().also { capabilitiesJson = it }
        } catch (error: Throwable) {
            failure(error)
        }
    }

    internal fun attachActivity(activity: PlayerActivity, playbackGeneration: Int): Boolean {
        if (retiringActivity.get() === activity && activity.isFinishing) {
            activity.finish()
            return false
        }
        // A stale Activity must never replace the current generation's player.
        if (!isGenerationActive(playbackGeneration)) {
            if (activity.intent.hasExtra(ReferencePlayerActivity.EXTRA_LAMPA_GENERATION)) {
                activity.finish()
            }
            return false
        }
        playerActivityPending = false
        nativeActivity = WeakReference(activity)
        activity.setLampaListener(playbackListener)
        // onCreate reads the launch intent after the first attach, and onNewIntent
        // rebuilds the reference player after the second one. Reapply the desired
        // state at both boundaries so an early pause/resume is not overwritten.
        activity.setLampaAutoplay(config?.autoplay == true)
        if (exoPlayer != null) updateSnapshot()
        return true
    }

    internal fun detachActivity(activity: PlayerActivity, playbackGeneration: Int) {
        val wasCurrentActivity = nativeActivity.get() === activity
        if (wasCurrentActivity) {
            nativeActivity = WeakReference(null)
            activity.setLampaListener(null)
            exoPlayer = null
        }
        if (retiringActivity.get() === activity) {
            retiringActivity = WeakReference(null)
            val pending = config
            if (playerActivityPending && nativeActivity.get() == null && pending != null &&
                isGenerationActive(generation)
            ) {
                mainHandler.post {
                    if (playerActivityPending && nativeActivity.get() == null && config === pending &&
                        isGenerationActive(generation)
                    ) {
                        try {
                            startNativeActivity(pending)
                        } catch (error: Exception) {
                            if (config === pending && isGenerationActive(generation)) {
                                releasePlayback(finishActivity = false)
                                generation += 1
                                fail("Cannot open the native player Activity", error)
                            }
                        }
                    }
                }
            }
            return
        }
        // A handover installs the replacement Activity before the old one is
        // destroyed. Never let that old onDestroy release the live generation.
        if (nativeActivity.get() == null && playbackGeneration == generation && config != null &&
            (activity.isFinishing || !activity.isChangingConfigurations)
        ) {
            release()
        }
    }

    internal fun releaseForExternalIntent(activity: PlayerActivity) {
        if (nativeActivity.get() === activity) release(finishActivity = false)
    }

    internal fun isGenerationActive(value: Int): Boolean =
        value == generation && config != null && state != "idle" && state != "released"

    fun handshake(activity: Activity) {
        initialize(activity)
        if (launcherActivity.get() !== activity) launcherActivity = WeakReference(activity)
        // MainActivity calls this after TauriActivity has loaded the Rust library.
        try {
            NativePlayerBridge.onContext(application ?: activity.applicationContext)
        } catch (_: UnsatisfiedLinkError) {
            // The lifecycle callback below retries if an embedding loads Rust late.
        }
    }

    override fun onActivityPaused(activity: Activity) {
        // Opening PlayerActivity pauses the WebView Activity too; that is not
        // an app-background transition and must not pause native playback.
        if (activity === launcherActivity.get() && nativeActivity.get() == null && !playerActivityPending) {
            lifecyclePause()
        }
    }

    override fun onActivityResumed(activity: Activity) {
        val currentLauncher = launcherActivity.get()
        if (activity !is PlayerActivity && (currentLauncher == null || currentLauncher.isFinishing)) {
            handshake(activity)
        }
        if (activity === launcherActivity.get()) lifecycleResume()
    }

    override fun onActivityDestroyed(activity: Activity) {
        if (activity === launcherActivity.get()) {
            launcherActivity = WeakReference(null)
            if (nativeActivity.get() == null) release()
        }
    }

    override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit
    override fun onActivityStarted(activity: Activity) = Unit
    override fun onActivityStopped(activity: Activity) = Unit
    override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit

    private fun execute(operation: String, request: JSONObject): JSONObject = when (operation) {
        "play" -> {
            val value = request.optJSONObject("config")
                ?: throw PlayerException("Play operation requires a 'config' object")
            prepare(value)
            stateResult()
        }
        "pause" -> {
            requireActivePlayback()
            lifecyclePaused = false
            resumeAfterLifecycle = false
            pausePlayback()
            stateResult()
        }
        "resume" -> {
            requireActivePlayback()
            lifecyclePaused = false
            resumeAfterLifecycle = false
            startPlayback()
            stateResult()
        }
        "stop" -> {
            requireActivePlayback()
            // Stop is terminal even while the Activity/player is still being
            // created. release() invalidates the generation before finish(), so
            // a late attach or READY callback cannot revive this session.
            release()
            stateResult()
        }
        "seek" -> {
            requireLoaded()
            val position = commandLong(request, "positionMs", "position", "time")
            val player = exoPlayer!!
            player.setSeekParameters(SeekParameters.EXACT)
            player.seekTo(position)
            updateSnapshot()
            stateResult()
        }
        "volume" -> {
            requireLoaded()
            val volume = request.opt("volume") as? Number
                ?: throw PlayerException("Volume command requires a numeric 'volume'")
            val value = volume.toFloat()
            if (!value.isFinite() || value < 0f || value > 1f) {
                throw PlayerException("Player volume must be between 0 and 1")
            }
            nativeActivity.get()?.setLampaVolume(value)
                ?: throw PlayerException("Native player Activity is unavailable")
            config = config?.copy(volume = value, volumeConfigured = true)
            updateSnapshot()
            stateResult()
        }
        "fullscreen" -> {
            requireLoaded()
            fullscreen = if (request.has("enabled") && !request.isNull("enabled")) {
                request.getBoolean("enabled")
            } else {
                !fullscreen
            }
            nativeActivity.get()?.setLampaFullscreen(fullscreen)
                ?: throw PlayerException("Native player Activity is unavailable")
            updateSnapshot()
            PlayerEvents.emit(generation, "fullscreen", "fullscreen" to fullscreen)
            stateResult()
        }
        "set_speed" -> {
            requireLoaded()
            val speed = (request.opt("speed") as? Number)?.toFloat()
                ?: throw PlayerException("Speed command requires a numeric 'speed'")
            if (!speed.isFinite() || speed < 0.25f || speed > 4f) {
                throw PlayerException("Playback speed must be between 0.25 and 4")
            }
            nativeActivity.get()?.setLampaSpeed(speed)
                ?: throw PlayerException("Native player Activity is unavailable")
            config = config?.copy(speed = speed, speedConfigured = true)
            updateSnapshot()
            stateResult()
        }
        "select_audio", "audio", "select_text", "select_subtitle", "subtitle" -> {
            selectTrack(operation, request)
            stateResult()
        }
        "disable_subtitles" -> {
            requireMedia3()
            exoPlayer!!.trackSelectionParameters = exoPlayer!!.trackSelectionParameters.buildUpon()
                .clearOverridesOfType(C.TRACK_TYPE_TEXT)
                .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                .build()
            defaultSubtitlePending = false
            selectedExternalSubtitleIndex = null
            subtitleSelectionPinned = true
            config = config?.copy(subtitlesEnabled = false)
            refreshTracks()
            emitPlaybackEvent(generation, "subtitle", "enabled" to false)
            stateResult()
        }
        "enable_subtitles" -> {
            requireMedia3()
            exoPlayer!!.trackSelectionParameters = exoPlayer!!.trackSelectionParameters.buildUpon()
                .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
                .build()
            config = config?.copy(subtitlesEnabled = true)
            selectedExternalSubtitleIndex = null
            subtitleSelectionPinned = false
            defaultSubtitlePending = config?.subtitles?.any { it.default } == true
            refreshTracks()
            emitPlaybackEvent(generation, "subtitle", "enabled" to true)
            stateResult()
        }
        "set_subtitles" -> {
            replaceExternalSubtitles(request)
            stateResult()
        }
        "select_external_subtitle" -> {
            selectExternalSubtitle(request)
            stateResult()
        }
        "lifecycle" -> when (request.optString("state")) {
            "pause", "background" -> {
                requireActivePlayback()
                lifecyclePause()
                stateResult()
            }
            "resume", "foreground" -> {
                requireActivePlayback()
                lifecycleResume()
                stateResult()
            }
            "destroy", "release" -> {
                release()
                stateResult()
            }
            else -> throw PlayerException("Unsupported lifecycle state '${request.optString("state")}'")
        }
        "release", "destroy" -> {
            release()
            stateResult()
        }
        else -> throw PlayerException("Unsupported native player operation '$operation'")
    }

    private fun prepare(value: JSONObject) {
        val parsed = PlayerConfig.fromJson(value)
        releasePlayback(finishActivity = true)
        generation += 1
        config = parsed
        backend = "none"
        readyGeneration = -1
        lastDurationMs = -1L
        cachedTracks = JSONArray()
        lifecyclePaused = false
        resumeAfterLifecycle = false
        fullscreen = false
        defaultSubtitlePending = parsed.subtitlesEnabled && parsed.subtitles.any { it.default }
        selectedExternalSubtitleIndex = null
        subtitleSelectionPinned = false
        setState("loading")
        try {
            startNativeActivity(parsed)
        } catch (error: Exception) {
            releasePlayback(finishActivity = false)
            generation += 1
            fail("Cannot open the native player Activity", error)
            throw PlayerException("Cannot open PlayerActivity: ${error.safeMessage()}")
        }
        if (parsed.subtitles.isNotEmpty()) {
            emitPlaybackEvent(
                generation,
                "subtitle",
                "subtitles" to externalSubtitlesJson(parsed.subtitles),
                "enabled" to parsed.subtitlesEnabled,
            )
        }
        updateSnapshot()
        startTicker()
    }

    private fun replaceExternalSubtitles(request: JSONObject) {
        requireMedia3()
        val current = config ?: throw PlayerException("No native player is loaded")
        val activity = nativeActivity.get()
            ?: throw PlayerException("Native player Activity is unavailable")
        val enabled = request.optBoolean("enabled", true)
        val subtitles = PlayerConfig.subtitlesFromJson(request)
        config = current.copy(subtitles = subtitles, subtitlesEnabled = enabled)
        defaultSubtitlePending = enabled && subtitles.any { it.default }
        selectedExternalSubtitleIndex = null
        subtitleSelectionPinned = false
        readyGeneration = -1
        cachedTracks = JSONArray()
        setState("loading")
        activity.replaceLampaSubtitles(
            subtitleConfigurations(subtitles),
            subtitleOffsetsUs(subtitles),
            enabled,
            subtitles.firstOrNull { it.default }?.uri,
        )
        emitPlaybackEvent(
            generation,
            "subtitle",
            "subtitles" to externalSubtitlesJson(subtitles),
            "enabled" to enabled,
        )
        updateSnapshot()
        startTicker()
    }

    private fun subtitleConfigurations(subtitles: List<ExternalSubtitle>): List<MediaItem.SubtitleConfiguration> =
        subtitles.map { subtitle ->
            MediaItem.SubtitleConfiguration.Builder(subtitle.uri)
                .setMimeType(subtitle.mimeType)
                .setId(subtitle.id)
                .setSelectionFlags(if (subtitle.default) C.SELECTION_FLAG_DEFAULT else 0)
                .apply {
                    subtitle.language?.let(::setLanguage)
                    subtitle.label?.let(::setLabel)
                }
                .build()
        }

    private fun subtitleOffsetsUs(subtitles: List<ExternalSubtitle>): Map<String, Long> =
        subtitles.mapNotNull { subtitle ->
            subtitle.offsetMs?.let { offsetMs ->
                subtitle.id to offsetMs.coerceIn(Long.MIN_VALUE / 1_000L, Long.MAX_VALUE / 1_000L) * 1_000L
            }
        }.toMap()

    private fun selectExternalSubtitle(request: JSONObject) {
        requireMedia3()
        val index = strictNonNegativeInt(request, "index")
        val subtitle = config?.subtitles?.getOrNull(index)
            ?: throw PlayerException("External subtitle index '$index' is not available")
        val player = exoPlayer!!
        val targetIds = setOf(subtitle.id, subtitle.uri.toString())
        var selection = findTrackByIds(player.currentTracks, C.TRACK_TYPE_TEXT, targetIds)
        if (selection == null) {
            selection = player.currentTracks.groups.firstOrNull { group ->
                group.type == C.TRACK_TYPE_TEXT && (0 until group.length).any { trackIndex ->
                    val format = group.getTrackFormat(trackIndex)
                    group.isTrackSupported(trackIndex) &&
                        ((subtitle.label != null && format.label == subtitle.label) ||
                            (subtitle.language != null && format.language == subtitle.language))
                }
            }?.let { group ->
                val trackIndex = (0 until group.length).first { trackIndex ->
                    val format = group.getTrackFormat(trackIndex)
                    group.isTrackSupported(trackIndex) &&
                        ((subtitle.label != null && format.label == subtitle.label) ||
                            (subtitle.language != null && format.language == subtitle.language))
                }
                group to trackIndex
            }
        }
        val selected = selection ?: throw PlayerException("External subtitle is not available in the current tracks")
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
            .setOverrideForType(TrackSelectionOverride(selected.first.mediaTrackGroup, selected.second))
            .build()
        defaultSubtitlePending = false
        selectedExternalSubtitleIndex = index
        subtitleSelectionPinned = true
        config = config?.copy(subtitlesEnabled = true)
        refreshTracks()
        emitPlaybackEvent(
            generation,
            "subtitle",
            "subtitles" to externalSubtitlesJson(config?.subtitles.orEmpty()),
            "index" to index,
            "enabled" to true,
        )
    }

    private fun selectTrack(operation: String, request: JSONObject) {
        requireMedia3()
        val player = exoPlayer!!
        val isText = operation in setOf("select_text", "select_subtitle", "subtitle")
        val type = if (isText) C.TRACK_TYPE_TEXT else C.TRACK_TYPE_AUDIO
        val selection = findTrack(player.currentTracks, type, request)
            ?: throw PlayerException("Requested ${if (isText) "text" else "audio"} track is not available")
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setTrackTypeDisabled(type, false)
            .setOverrideForType(
                TrackSelectionOverride(selection.first.mediaTrackGroup, selection.second)
            )
            .build()
        if (isText) {
            defaultSubtitlePending = false
            val format = selection.first.getTrackFormat(selection.second)
            selectedExternalSubtitleIndex = config?.subtitles?.indexOfFirst { subtitle ->
                subtitle.id == format.id || subtitle.uri.toString() == format.id
            }?.takeIf { it >= 0 }
            subtitleSelectionPinned = true
            config = config?.copy(subtitlesEnabled = true)
        }
        refreshTracks()
    }

    private fun findTrack(tracks: Tracks, type: Int, request: JSONObject): Pair<Tracks.Group, Int>? {
        val id = request.opt("id") as? String
        if (id != null) {
            return findTrackByIds(tracks, type, setOf(id))
        }
        if (!request.has("groupIndex") || !request.has("trackIndex")) {
            throw PlayerException("Track selection requires 'groupIndex' and 'trackIndex'")
        }
        val groupIndex = strictNonNegativeInt(request, "groupIndex")
        val trackIndex = strictNonNegativeInt(request, "trackIndex")
        val group = tracks.groups.getOrNull(groupIndex)
            ?: throw PlayerException("Track group '$groupIndex' is not available")
        if (group.type != type) throw PlayerException("Track group '$groupIndex' has the wrong media type")
        if (trackIndex !in 0 until group.length) throw PlayerException("Track '$trackIndex' is not available in group '$groupIndex'")
        if (!group.isTrackSupported(trackIndex)) throw PlayerException("Track is not supported by this device")
        return group to trackIndex
    }

    private fun findTrackByIds(tracks: Tracks, type: Int, ids: Set<String>): Pair<Tracks.Group, Int>? {
        tracks.groups.forEachIndexed { groupIndex, group ->
            if (group.type != type) return@forEachIndexed
            for (trackIndex in 0 until group.length) {
                if (!group.isTrackSupported(trackIndex)) continue
                val format = group.getTrackFormat(trackIndex)
                if (format.id in ids || trackId(format, trackTypeName(type), groupIndex, trackIndex) in ids) {
                    return group to trackIndex
                }
            }
        }
        return null
    }

    private fun applyDefaultSubtitle(player: ExoPlayer) {
        if (!defaultSubtitlePending || config?.subtitlesEnabled != true) {
            defaultSubtitlePending = false
            return
        }
        val currentConfig = config ?: return
        val subtitle = selectedExternalSubtitleIndex?.let(currentConfig.subtitles::getOrNull)
            ?: if (!subtitleSelectionPinned) currentConfig.subtitles.firstOrNull { it.default } else null
        if (subtitle == null) {
            if (!subtitleSelectionPinned) defaultSubtitlePending = false
            return
        }
        val ids = mutableSetOf(subtitle.id, subtitle.uri.toString())
        if (!subtitleSelectionPinned) {
            nativeActivity.get()?.getLampaDefaultSubtitle()?.toString()?.let(ids::add)
        }
        val selection = findTrackByIds(player.currentTracks, C.TRACK_TYPE_TEXT, ids) ?: return
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
            .setOverrideForType(TrackSelectionOverride(selection.first.mediaTrackGroup, selection.second))
            .build()
        defaultSubtitlePending = false
    }

    private fun onPlayerCreated(player: ExoPlayer) {
        if (nativeActivity.get()?.getCurrentPlayer() !== player || !isGenerationActive(generation)) return
        exoPlayer = player
        backend = "media3"
        readyGeneration = -1
        lastDurationMs = -1L
        cachedTracks = JSONArray()
        // Re-arm only the launch default or an explicitly picked external
        // subtitle. A pinned embedded/off choice belongs to the reference
        // player's saved track state and must not be overwritten here.
        defaultSubtitlePending = config?.subtitlesEnabled == true &&
            (selectedExternalSubtitleIndex != null ||
                (!subtitleSelectionPinned && config?.subtitles?.any { it.default } == true))
        // pause/resume may arrive before the reference Activity has built its
        // ExoPlayer. config.autoplay is the desired state across that window.
        if (player.playWhenReady != config?.autoplay) {
            player.playWhenReady = config?.autoplay == true
        }
        if (state !in setOf("stopped", "ended", "error", "released")) setState("loading")
        updateSnapshot()
    }

    private fun onPlayerReleased(player: ExoPlayer) {
        if (exoPlayer !== player) return
        exoPlayer = null
        readyGeneration = -1
        cachedTracks = JSONArray()
        // Tracks/subtitle events buffered for the old player must not be
        // delivered as if they belonged to its replacement.
        pendingPlaybackEvents.clear()
        if (isGenerationActive(generation) && state !in setOf("stopped", "ended", "error", "released")) {
            setState("loading")
        } else {
            updateSnapshot()
        }
    }

    private fun onTracksChanged(tracks: Tracks) = refreshTracks()

    private fun onPlaybackStateChanged(playbackState: Int) {
        val player = exoPlayer ?: return
        if (!isGenerationActive(generation)) return
        when (playbackState) {
            Player.STATE_READY -> {
                if (readyGeneration != generation) {
                    applyDefaultSubtitle(player)
                    refreshTracks()
                    readyGeneration = generation
                    var shouldPlay = player.playWhenReady
                    if (config?.autoplay == false) {
                        shouldPlay = false
                        player.pause()
                    }
                    setState(if (shouldPlay) "playing" else "ready")
                    PlayerEvents.emit(
                        generation,
                        "ready",
                        "backend" to backend,
                        "positionMs" to positionMs(),
                        "durationMs" to durationMs().takeIf { it >= 0 },
                        "playing" to shouldPlay,
                        "paused" to !shouldPlay,
                    )
                    updateSnapshot()
                    flushPendingPlaybackEvents()
                } else {
                    setState(if (player.isPlaying) "playing" else "ready")
                }
            }
            Player.STATE_ENDED -> {
                setState("ended")
                PlayerEvents.emit(
                    generation,
                    "ended",
                    "positionMs" to positionMs(),
                    "durationMs" to durationMs(),
                    "playing" to false,
                )
            }
            Player.STATE_BUFFERING -> setState("buffering")
        }
        updateSnapshot()
    }

    private fun onIsPlayingChanged(isPlaying: Boolean) {
        if (!isGenerationActive(generation) || readyGeneration != generation ||
            state in setOf("ended", "stopped", "error", "released")
        ) return
        setState(if (isPlaying) "playing" else "paused")
        updateSnapshot()
    }

    private fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) = updateSnapshot()

    private fun onPlayerError(error: PlaybackException) {
        // The reference Activity classifies the error after its recovery ladder.
    }

    private fun onLampaPlaybackError(error: PlaybackException, terminal: Boolean) {
        if (!isGenerationActive(generation)) return
        if (terminal) {
            fail("Reference player playback failed", error)
        } else {
            setState("loading")
        }
    }

    private fun startPlayback() {
        requireActivePlayback()
        config = config?.copy(autoplay = true)
        nativeActivity.get()?.setLampaAutoplay(true)
        val player = exoPlayer
        if (player == null) {
            // The launch is still in flight. attachActivity/onPlayerCreated will
            // apply this desired state instead of dropping the command.
            updateSnapshot()
            return
        }
        if (player.playbackState == Player.STATE_IDLE) {
            setState("loading")
            player.prepare()
        }
        player.play()
        startTicker()
    }

    private fun pausePlayback() {
        requireActivePlayback()
        config = config?.copy(autoplay = false)
        nativeActivity.get()?.setLampaAutoplay(false)
        val player = exoPlayer
        if (player == null) {
            updateSnapshot()
            return
        }
        player.pause()
        if (state !in setOf("loading", "buffering", "ended", "stopped", "error")) setState("paused")
        updateSnapshot()
    }

    internal fun lifecyclePause() {
        if (!isGenerationActive(generation) || lifecyclePaused) return
        lifecyclePaused = true
        val player = exoPlayer
        resumeAfterLifecycle = player?.playWhenReady ?: config?.autoplay == true
        config = config?.copy(autoplay = false)
        nativeActivity.get()?.setLampaAutoplay(false)
        player?.pause()
        if (state !in setOf("loading", "buffering", "ended", "stopped", "error")) setState("paused")
        updateSnapshot()
    }

    internal fun lifecycleResume() {
        if (!isGenerationActive(generation) || !lifecyclePaused) return
        lifecyclePaused = false
        if (resumeAfterLifecycle && state !in setOf("ended", "stopped", "error", "released")) {
            resumeAfterLifecycle = false
            startPlayback()
        }
        updateSnapshot()
    }

    private fun startNativeActivity(current: PlayerConfig) {
        val retiring = retiringActivity.get()
        if (retiring != null && !retiring.isDestroyed) {
            playerActivityPending = true
            return
        }
        retiringActivity = WeakReference(null)
        val host = launcherActivity.get()
        val context = host ?: application
            ?: throw PlayerException("Android application context is unavailable")
        val intent = Intent(context, LampaPlayerActivity::class.java).apply {
            setData(current.uri)
            current.mimeType?.let(::setType)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            putExtra(ReferencePlayerActivity.EXTRA_LAMPA_GENERATION, generation)
            putExtra(ReferencePlayerActivity.EXTRA_LAMPA_START_MS, current.startTimeMs)
            putExtra(ReferencePlayerActivity.EXTRA_LAMPA_AUTOPLAY, current.autoplay)
            if (current.volumeConfigured) {
                putExtra(ReferencePlayerActivity.EXTRA_LAMPA_VOLUME, current.volume)
            }
            if (current.speedConfigured) {
                putExtra(ReferencePlayerActivity.EXTRA_LAMPA_SPEED, current.speed)
            }
            putExtra(ReferencePlayerActivity.EXTRA_LAMPA_REPEAT, current.repeat)
            putExtra(ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLES_ENABLED, current.subtitlesEnabled)
            current.rangeHeader?.let { putExtra(ReferencePlayerActivity.EXTRA_LAMPA_RANGE, it) }
            putExtra("title", current.title)
            current.thumbnail?.let { putExtra("thumbnail", it.toString()) }

            val headers = ArrayList<String>(2 + current.headers.size * 2)
            headers.add("User-Agent")
            headers.add(current.userAgent)
            current.headers.forEach { (name, value) ->
                headers.add(name)
                headers.add(value)
            }
            putExtra("headers", headers.toTypedArray())

            if (current.subtitles.isNotEmpty()) {
                putExtra("subs", current.subtitles.map { it.uri }.toTypedArray())
                putExtra("subs.name", Array(current.subtitles.size) {
                    current.subtitles[it].label
                })
                putExtra(
                    ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLE_MIMES,
                    current.subtitles.map { it.mimeType }.toTypedArray(),
                )
                putExtra(
                    ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLE_LANGUAGES,
                    Array(current.subtitles.size) {
                        current.subtitles[it].language
                    },
                )
                current.subtitles.firstOrNull { it.default }?.let { subtitle ->
                    putExtra("subs.enable", arrayOf(subtitle.uri))
                    putExtra(ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLE_DEFAULT, subtitle.uri.toString())
                }
                val offsetIds = ArrayList<String>()
                val offsetsMs = ArrayList<Long>()
                current.subtitles.forEach { subtitle ->
                    val offset = subtitle.offsetMs ?: return@forEach
                    val safeOffset = offset.coerceIn(Long.MIN_VALUE / 1_000L, Long.MAX_VALUE / 1_000L)
                    // The reference API initially uses the URI as Format.id;
                    // replacement subtitle configurations use the launcher id.
                    offsetIds.add(subtitle.id)
                    offsetIds.add(subtitle.uri.toString())
                    offsetsMs.add(safeOffset)
                    offsetsMs.add(safeOffset)
                }
                if (offsetIds.isNotEmpty()) {
                    putExtra(ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLE_OFFSET_IDS, offsetIds.toTypedArray())
                    putExtra(
                        ReferencePlayerActivity.EXTRA_LAMPA_SUBTITLE_OFFSETS_MS,
                        offsetsMs.toLongArray(),
                    )
                }
            }
            // The reference Activity is singleTask. CLEAR_TOP replaces a
            // finishing session instead of creating a concurrent player.
            addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_NO_ANIMATION)
        }
        if (host == null) intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        playerActivityPending = true
        try {
            if (host != null) {
                host.startActivity(intent)
                host.overridePendingTransition(0, 0)
            } else {
                context.startActivity(intent)
            }
        } catch (_: ActivityNotFoundException) {
            playerActivityPending = false
            throw PlayerException("PlayerActivity is not declared in AndroidManifest.xml")
        } catch (_: SecurityException) {
            playerActivityPending = false
            throw PlayerException("Android denied launching PlayerActivity")
        }
    }

    private fun emitPlaybackEvent(
        generation: Int,
        type: String,
        vararg values: Pair<String, Any?>,
    ) {
        if (generation != this.generation) return
        if (readyGeneration != generation && type in setOf("subtitle", "tracks")) {
            pendingPlaybackEvents += PendingPlaybackEvent(generation, type, values.toList())
            return
        }
        PlayerEvents.emit(generation, type, *values)
    }

    private fun flushPendingPlaybackEvents() {
        val ready = readyGeneration
        if (ready < 0) return
        val events = pendingPlaybackEvents.filter { it.generation == ready }
        pendingPlaybackEvents.clear()
        events.forEach { event ->
            PlayerEvents.emit(event.generation, event.type, *event.values.toTypedArray())
        }
    }

    private fun refreshTracks() {
        if (!isGenerationActive(generation)) return
        val player = exoPlayer
        // Before READY the reference listener may still restore its saved tracks.
        // Apply the Lampa selection from the READY callback, after that restore.
        if (player != null && readyGeneration == generation) applyDefaultSubtitle(player)
        cachedTracks = if (player != null) tracksJson(player.currentTracks) else JSONArray()
        updateSnapshot()
        emitPlaybackEvent(
            generation,
            "tracks",
            "backend" to backend,
            "tracks" to flattenTracks(cachedTracks),
            "audio" to flattenTracks(cachedTracks, "audio"),
            "subtitles" to flattenTracks(cachedTracks, "text"),
        )
    }

    private fun externalSubtitlesJson(subtitles: List<ExternalSubtitle>): JSONArray = JSONArray().also { result ->
        subtitles.forEach { subtitle ->
            result.put(JSONObject().apply {
                put("url", subtitle.uri.toString())
                put("id", subtitle.id)
                put("index", subtitle.externalIndex)
                put("externalIndex", subtitle.externalIndex)
                put("default", subtitle.default)
                put("mimeType", subtitle.mimeType)
                subtitle.label?.let { put("label", it); put("title", it) }
                subtitle.language?.let { put("language", it); put("lang", it) }
                subtitle.offsetMs?.let { put("offsetMs", it) }
            })
        }
    }

    private fun tracksJson(tracks: Tracks): JSONArray {
        val result = JSONArray()
        tracks.groups.forEachIndexed { groupIndex, group ->
            val type = when (group.type) {
                C.TRACK_TYPE_AUDIO -> "audio"
                C.TRACK_TYPE_TEXT -> "text"
                C.TRACK_TYPE_VIDEO -> "video"
                else -> return@forEachIndexed
            }
            val trackGroup = JSONObject()
            trackGroup.put("groupIndex", groupIndex)
            trackGroup.put("type", type)
            trackGroup.put("adaptive", group.isAdaptiveSupported())
            trackGroup.put("tracks", JSONArray().also { array ->
                for (trackIndex in 0 until group.length) {
                    val format = group.getTrackFormat(trackIndex)
                    array.put(formatJson(format, type, groupIndex, trackIndex, group.isTrackSelected(trackIndex), group.isTrackSupported(trackIndex)))
                }
            })
            result.put(trackGroup)
        }
        return result
    }

    private fun flattenTracks(groups: JSONArray, type: String? = null): JSONArray = JSONArray().also { result ->
        for (groupIndex in 0 until groups.length()) {
            val group = groups.optJSONObject(groupIndex) ?: continue
            if (type != null && group.optString("type") != type) continue
            val tracks = group.optJSONArray("tracks") ?: continue
            for (trackIndex in 0 until tracks.length()) {
                result.put(tracks.optJSONObject(trackIndex) ?: JSONObject())
            }
        }
    }

    private fun formatJson(
        format: Format,
        type: String,
        groupIndex: Int,
        trackIndex: Int,
        selected: Boolean,
        supported: Boolean,
    ): JSONObject = JSONObject().apply {
        put("id", trackId(format, type, groupIndex, trackIndex))
        put("groupId", groupIndex)
        put("trackIndex", trackIndex)
        put("type", type)
        put("label", format.label ?: JSONObject.NULL)
        put("language", format.language ?: JSONObject.NULL)
        put("languageName", format.language?.takeIf { it.isNotBlank() && it != "und" }
            ?.let { Locale(it).displayLanguage } ?: JSONObject.NULL)
        put("codecs", format.codecs ?: JSONObject.NULL)
        put("codecName", codecDisplayName(format.sampleMimeType) ?: codecDisplayName(format.codecs) ?: JSONObject.NULL)
        put("mimeType", format.sampleMimeType ?: JSONObject.NULL)
        put("width", format.width.takeIf { it > 0 } ?: JSONObject.NULL)
        put("height", format.height.takeIf { it > 0 } ?: JSONObject.NULL)
        put("channelCount", format.channelCount.takeIf { it > 0 } ?: JSONObject.NULL)
        put("averageBitrate", format.averageBitrate.takeIf { it > 0 } ?: JSONObject.NULL)
        put("peakBitrate", format.peakBitrate.takeIf { it > 0 } ?: JSONObject.NULL)
        put("selectionFlags", format.selectionFlags)
        put("roleFlags", format.roleFlags)
        put("selected", selected)
        put("supported", supported)
    }

    private fun trackTypeName(type: Int): String = when (type) {
        C.TRACK_TYPE_AUDIO -> "audio"
        C.TRACK_TYPE_TEXT -> "text"
        C.TRACK_TYPE_VIDEO -> "video"
        else -> "other"
    }

    private fun trackId(format: Format, type: String, groupIndex: Int, trackIndex: Int): String =
        format.id ?: "$type:$groupIndex:$trackIndex"

    private fun codecDisplayName(value: String?): String? = when (value?.lowercase(Locale.ROOT)) {
        "video/avc", "avc1", "avc" -> "H.264"
        "video/hevc", "hvc1", "hev1", "h265" -> "H.265"
        "video/av01", "av01" -> "AV1"
        "video/x-vnd.on2.vp9", "vp9" -> "VP9"
        "video/x-vnd.on2.vp8", "vp8" -> "VP8"
        "video/mpeg2", "mpeg2" -> "MPEG-2"
        "audio/mp4a-latm", "mp4a", "aac" -> "AAC"
        "audio/mpeg", "mp3" -> "MP3"
        "audio/ac3", "ac-3" -> "AC-3"
        "audio/eac3", "ec-3" -> "E-AC-3"
        "audio/dts", "audio/vnd.dts", "dts" -> "DTS"
        "audio/vnd.dts.hd", "dts-hd" -> "DTS-HD"
        "audio/truehd", "audio/true-hd", "mlp", "truehd" -> "TrueHD"
        "audio/opus", "opus" -> "Opus"
        "audio/flac", "flac" -> "FLAC"
        "audio/vorbis", "vorbis" -> "Vorbis"
        "application/x-subrip", "application/subrip" -> "SRT"
        "text/vtt", "application/vtt" -> "VTT"
        "text/x-ssa", "application/x-ssa" -> "SSA"
        "application/ttml+xml" -> "TTML"
        else -> null
    }

    private fun setState(value: String) {
        state = value
        updateSnapshot()
        val playing = exoPlayer?.isPlaying == true
        PlayerEvents.emit(
            generation,
            "state",
            "state" to value,
            "backend" to backend,
            "playing" to playing,
            "paused" to !playing,
            "positionMs" to positionMs(),
            "durationMs" to durationMs().takeIf { it >= 0 },
        )
    }

    private fun updateSnapshot() {
        val snapshot = stateResult()
        snapshot.put("asOfMs", SystemClock.elapsedRealtime())
        snapshot.put("hasCustomHeaders", config?.headers?.isNotEmpty() == true || config?.rangeHeader != null)
        snapshotJson = snapshot.toString()
        val duration = durationMs()
        if (duration >= 0 && duration != lastDurationMs) {
            PlayerEvents.emit(generation, "durationchange", "durationMs" to duration, "backend" to backend)
            lastDurationMs = duration
        }
    }

    private fun stateResult(): JSONObject = JSONObject().apply {
        val playing = exoPlayer?.isPlaying == true
        put("sessionId", playerSessionId(generation))
        put("state", state)
        put("backend", backend)
        put("positionMs", positionMs())
        put("durationMs", durationMs().takeIf { it >= 0 } ?: JSONObject.NULL)
        put("bufferedPositionMs", bufferedPositionMs().takeIf { it >= 0 } ?: JSONObject.NULL)
        put("volume", exoPlayer?.volume ?: config?.volume ?: 1f)
        put("speed", exoPlayer?.playbackParameters?.speed ?: config?.speed ?: 1f)
        put("playing", playing)
        put("paused", !playing)
        put("fullscreen", fullscreen)
        put("title", config?.title ?: "")
        put("tracks", cachedTracks)
        put("subtitleSelectionSupported", exoPlayer != null)
    }

    private fun positionMs(): Long = exoPlayer?.currentPosition ?: 0L
    private fun bufferedPositionMs(): Long = exoPlayer?.bufferedPosition ?: -1L
    private fun durationMs(): Long {
        val value = exoPlayer?.duration ?: -1L
        return if (value == C.TIME_UNSET) -1L else value
    }

    private val ticker = object : Runnable {
        override fun run() {
            if (!tickerRunning) return
            if (exoPlayer != null) {
                updateSnapshot()
                val now = SystemClock.elapsedRealtime()
                if (state != "error" && state != "released" && state != "idle" &&
                    now - lastTimeupdateMs >= TIMEUPDATE_INTERVAL_MS
                ) {
                    lastTimeupdateMs = now
                    val playing = exoPlayer?.isPlaying == true
                    PlayerEvents.emit(
                        generation,
                        "timeupdate",
                        "positionMs" to positionMs(),
                        "durationMs" to durationMs().takeIf { it >= 0 },
                        "bufferedPositionMs" to bufferedPositionMs().takeIf { it >= 0 },
                        "state" to state,
                        "backend" to backend,
                        "playing" to playing,
                        "paused" to !playing,
                    )
                }
            }
            mainHandler.postDelayed(this, TIMEUPDATE_INTERVAL_MS)
        }
    }

    private fun startTicker() {
        if (tickerRunning) return
        tickerRunning = true
        lastTimeupdateMs = 0L
        mainHandler.post(ticker)
    }

    private fun fail(message: String, error: Throwable? = null) {
        setState("error")
        val errorCode: Int = (error as? PlaybackException)?.errorCode ?: -1
        PlayerEvents.emit(
            generation,
            "error",
            "message" to if (error == null) message else "$message: ${error.safeMessage()}",
            "code" to errorCode,
            "backend" to backend,
            "recoverable" to false,
        )
        updateSnapshot()
    }

    private fun releasePlayback(finishActivity: Boolean) {
        playerActivityPending = false
        pendingPlaybackEvents.clear()
        val oldActivity = nativeActivity.get()
        if (finishActivity && oldActivity != null) {
            retiringActivity = WeakReference(oldActivity)
        }
        nativeActivity = WeakReference(null)
        config = null
        oldActivity?.setLampaListener(null)
        if (oldActivity?.getCurrentPlayer() != null) oldActivity.releasePlayer(false)
        exoPlayer = null
        backend = "none"
        cachedTracks = JSONArray()
        defaultSubtitlePending = false
        selectedExternalSubtitleIndex = null
        subtitleSelectionPinned = false
        if (finishActivity) oldActivity?.finish()
    }

    private fun release(finishActivity: Boolean = true) {
        val releasedGeneration = generation
        // Invalidate first: finish() and releasePlayer() may synchronously call
        // listener/detach hooks, and a pending Activity may attach afterwards.
        generation += 1
        if (tickerRunning) {
            tickerRunning = false
            mainHandler.removeCallbacks(ticker)
        }
        releasePlayback(finishActivity = finishActivity)
        readyGeneration = -1
        lastDurationMs = -1L
        lifecyclePaused = false
        resumeAfterLifecycle = false
        fullscreen = false
        state = "released"
        updateSnapshot()
        // The terminal event belongs to the session that actually ended, not to
        // the fresh generation used to make subsequent commands stale.
        PlayerEvents.emit(releasedGeneration, "released", "backend" to "none")
    }

    private fun requireActivePlayback() {
        if (!isGenerationActive(generation)) {
            throw PlayerException("No native player session is active")
        }
    }

    private fun requireLoaded() {
        if (exoPlayer == null) throw PlayerException("No native player is loaded")
    }

    private fun requireMedia3() {
        if (exoPlayer == null) throw PlayerException("Track selection is not supported before the reference player is ready")
    }

    private fun commandLong(request: JSONObject, vararg keys: String): Long {
        keys.forEach { key ->
            if (request.has(key) && !request.isNull(key)) {
                val value = request.opt(key) as? Number
                    ?: throw PlayerException("Seek field '$key' must be a number")
                val double = value.toDouble()
                if (!double.isFinite() || double < 0.0 || double > Long.MAX_VALUE.toDouble()) {
                    throw PlayerException("Seek position must be a finite non-negative number")
                }
                return double.toLong()
            }
        }
        throw PlayerException("Seek command requires 'positionMs'")
    }

    private fun strictNonNegativeInt(request: JSONObject, key: String): Int {
        val value = request.opt(key) as? Number ?: throw PlayerException("Track field '$key' must be an integer")
        val double = value.toDouble()
        if (!double.isFinite() || double < 0.0 || double > Int.MAX_VALUE || double % 1.0 != 0.0) {
            throw PlayerException("Track field '$key' must be a non-negative integer")
        }
        return double.toInt()
    }

    private fun <T> onMain(block: () -> T): T {
        if (Looper.myLooper() == Looper.getMainLooper()) return block()
        val latch = CountDownLatch(1)
        var value: T? = null
        var failure: Throwable? = null
        mainHandler.post {
            try {
                value = block()
            } catch (error: Throwable) {
                failure = error
            } finally {
                latch.countDown()
            }
        }
        if (!latch.await(COMMAND_TIMEOUT_SECONDS, TimeUnit.SECONDS)) {
            throw PlayerException("Android player command timed out")
        }
        failure?.let { throw it }
        @Suppress("UNCHECKED_CAST")
        return value as T
    }

    private fun failure(error: Throwable): String =
        JSONObject().put("ok", false).put("error", error.safeMessage()).toString()

    private fun Throwable.safeMessage(): String {
        val message = message ?: javaClass.simpleName
        return if (message.length <= 2_048) message else message.take(2_048) + "…"
    }

    private fun buildCapabilities(): String {
        val media3Available = classAvailable("androidx.media3.exoplayer.ExoPlayer")
        val referencePlayerAvailable = classAvailable("com.brouken.player.PlayerActivity")
        val ffmpeg = runCatching {
            androidx.media3.decoder.ffmpeg.FfmpegLibrary.isAvailable()
        }
        val ffmpegAvailable = ffmpeg.getOrDefault(false)
        val ffmpegVersion = if (ffmpegAvailable) runCatching {
            androidx.media3.decoder.ffmpeg.FfmpegLibrary.getVersion()
        }.getOrNull() else null
        val regularCodecs = runCatching { MediaCodecList(MediaCodecList.REGULAR_CODECS) }.getOrNull()
        val decoderInfos = regularCodecs?.codecInfos?.toList().orEmpty()
        val outputEncodings = runCatching {
            val manager = application?.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
            manager?.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
                ?.flatMap { device: AudioDeviceInfo -> device.encodings.toList() }
                ?.toSet()
                .orEmpty()
        }.getOrDefault(emptySet())

        val ffmpegFormats = JSONObject()
        val ffmpegErrors = JSONObject()
        val audioCodecs = JSONObject()
        ffmpeg.exceptionOrNull()?.let { ffmpegErrors.put("load", it.safeMessage()) }
        val requestedAudioMimes = listOf(
            "audio/dts",
            "audio/vnd.dts.hd",
            "audio/truehd",
            "audio/mp4a-latm",
            "audio/ac3",
            "audio/eac3",
            "audio/opus",
            "audio/flac",
        )
        requestedAudioMimes.forEach { mime ->
            val canonicalMime = canonicalAudioMime(mime)
            val platformDecode = decoderInfos.any { info ->
                !info.isEncoder && info.supportedTypes.any { it.equals(canonicalMime, ignoreCase = true) }
            }
            val ffmpegSupported = if (ffmpegAvailable) runCatching {
                androidx.media3.decoder.ffmpeg.FfmpegLibrary.supportsFormat(canonicalMime)
            } else Result.success(false)
            val ffmpegDecode = ffmpegSupported.getOrDefault(false)
            ffmpegFormats.put(mime, ffmpegDecode)
            ffmpegSupported.exceptionOrNull()?.let { ffmpegErrors.put(mime, it.safeMessage()) }
            val passthroughEncoding = when (mime) {
                "audio/ac3" -> AudioFormat.ENCODING_AC3
                "audio/eac3" -> AudioFormat.ENCODING_E_AC3
                "audio/dts" -> AudioFormat.ENCODING_DTS
                "audio/vnd.dts.hd" -> AudioFormat.ENCODING_DTS_HD
                "audio/truehd" -> AudioFormat.ENCODING_DOLBY_TRUEHD
                else -> null
            }
            val passthrough = passthroughEncoding != null && outputEncodings.contains(passthroughEncoding)
            audioCodecs.put(mime, JSONObject().apply {
                put("platformDecode", platformDecode)
                put("ffmpegDecode", ffmpegDecode)
                put("softwareDecode", ffmpegDecode)
                put("passthrough", passthrough)
                put("decode", platformDecode || ffmpegDecode)
                put("playbackRoute", platformDecode || ffmpegDecode || passthrough)
            })
        }

        val codecs = JSONArray()
        var decoderCount = 0
        var secureDecoderCount = 0
        decoderInfos.take(512).forEach { info ->
            if (info.isEncoder || info.supportedTypes.isEmpty()) return@forEach
            decoderCount += 1
            val capabilities = info.getCapabilitiesForType(info.supportedTypes.first())
            val secure = capabilities.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_SecurePlayback)
            if (secure) secureDecoderCount += 1
            codecs.put(JSONObject().apply {
                put("name", info.name)
                put("alias", Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && info.isAlias)
                put("supportedTypes", JSONArray(info.supportedTypes.toList()))
                put("vendor", Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && info.isVendor)
                put("hardwareAccelerated", Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && info.isHardwareAccelerated)
                put("softwareOnly", Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && info.isSoftwareOnly)
                put("securePlayback", secure)
                put("tunneledPlayback", capabilities.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_TunneledPlayback))
                put("maxInstances", if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) capabilities.maxSupportedInstances else -1)
                put("colorFormats", JSONArray(capabilities.colorFormats.toList()))
                put("profileLevels", JSONArray(capabilities.profileLevels.map { "${it.profile}/${it.level}" }))
            })
        }
        val supported16KbAbis = if (Build.VERSION.SDK_INT >= 35) runCatching {
            @Suppress("UNCHECKED_CAST")
            Build::class.java.getField("SUPPORTED_16_KB_PAGE_SIZE_ABIS").get(null) as Array<String>
        }.getOrNull().orEmpty().toList() else emptyList()
        val result = JSONObject().apply {
            put("ok", true)
            put("platform", "android")
            put("minSdk", 24)
            put("sdkInt", Build.VERSION.SDK_INT)
            put("abis", JSONArray(Build.SUPPORTED_ABIS.toList()))
            put("arm64", Build.SUPPORTED_64_BIT_ABIS.contains("arm64-v8a"))
            put("supports16KbPages", supported16KbAbis.contains("arm64-v8a"))
            put("backend", if (media3Available && referencePlayerAvailable) "media3" else "unavailable")
            put("referencePlayer", referencePlayerAvailable)
            put("media3", media3Available)
            put("systemMediaPlayer", false)
            put("ffmpegExtensionAvailable", ffmpegAvailable)
            put("ffmpegVersion", ffmpegVersion ?: JSONObject.NULL)
            put("ffmpegFormats", ffmpegFormats)
            put("ffmpegErrors", ffmpegErrors)
            put("audioCodecs", audioCodecs)
            put("httpHeaders", true)
            put("byteRange", true)
            put("externalSubtitles", media3Available)
            put("textTrackSelection", media3Available)
            put("adaptiveStreaming", media3Available)
            put("playlists", referencePlayerAvailable)
            put("pictureInPicture", referencePlayerAvailable)
            put("equalizer", referencePlayerAvailable)
            put("togetherRooms", referencePlayerAvailable)
            put("subtitleSearch", referencePlayerAvailable)
            put("hls", media3Available && classAvailable("androidx.media3.exoplayer.hls.HlsMediaSource"))
            put("dash", media3Available && classAvailable("androidx.media3.exoplayer.dash.DashMediaSource"))
            put("smoothStreaming", media3Available && classAvailable("androidx.media3.exoplayer.smoothstreaming.SsMediaSource"))
            put("decoderCount", decoderCount)
            put("secureDecoderCount", secureDecoderCount)
            put("codecs", codecs)
        }
        return result.toString()
    }

    private fun classAvailable(name: String): Boolean = runCatching { Class.forName(name) }.isSuccess

    @Suppress("unused")
    internal fun supportsMimeType(mimeType: String): Boolean {
        val canonicalMime = canonicalAudioMime(mimeType)
        val platform = runCatching {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
                !info.isEncoder && info.supportedTypes.any { it.equals(canonicalMime, ignoreCase = true) }
            }
        }.getOrDefault(false)
        val ffmpeg = runCatching {
            androidx.media3.decoder.ffmpeg.FfmpegLibrary.isAvailable() &&
                androidx.media3.decoder.ffmpeg.FfmpegLibrary.supportsFormat(canonicalMime)
        }.getOrDefault(false)
        return platform || ffmpeg
    }
}
