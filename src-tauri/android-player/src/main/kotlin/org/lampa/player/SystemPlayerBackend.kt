package org.lampa.player

import android.content.Context
import android.media.AudioAttributes
import android.media.MediaPlayer
import android.view.SurfaceHolder
import org.json.JSONArray

interface SystemPlayerListener {
    fun onSystemPrepared(backend: SystemPlayerBackend)
    fun onSystemCompletion(backend: SystemPlayerBackend)
    fun onSystemError(backend: SystemPlayerBackend, what: Int, extra: Int)
    fun onSystemBuffering(backend: SystemPlayerBackend, buffering: Boolean)
}

/** Platform fallback used when Media3 is absent or cannot initialize a decoder. */
class SystemPlayerBackend : MediaPlayer.OnErrorListener,
    MediaPlayer.OnCompletionListener,
    MediaPlayer.OnPreparedListener,
    MediaPlayer.OnInfoListener {

    val name: String = "system"
    var isPrepared: Boolean = false
        private set
    var isPreparing: Boolean = false
        private set
    var isPlaying: Boolean = false
        private set

    private var player: MediaPlayer? = null
    private var listener: SystemPlayerListener? = null
    private var config: PlayerConfig? = null
    private var pendingSpeed: Float? = null

    internal fun prepare(context: Context, config: PlayerConfig, listener: SystemPlayerListener) {
        release()
        this.config = config
        this.listener = listener
        pendingSpeed = config.speed
        val mediaPlayer = MediaPlayer()
        player = mediaPlayer
        try {
            mediaPlayer.setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build()
            )
            mediaPlayer.setDataSource(context, config.uri, config.requestHeaders())
            mediaPlayer.setDisplay(null)
            mediaPlayer.setOnPreparedListener(this)
            mediaPlayer.setOnCompletionListener(this)
            mediaPlayer.setOnErrorListener(this)
            mediaPlayer.setOnInfoListener(this)
            mediaPlayer.isLooping = config.repeat
            mediaPlayer.setVolume(config.volume, config.volume)
            mediaPlayer.setScreenOnWhilePlaying(true)
            isPreparing = true
            mediaPlayer.prepareAsync()
        } catch (error: Exception) {
            release()
            throw PlayerException("System MediaPlayer preparation failed: ${error.message ?: error.javaClass.simpleName}")
        }
    }

    fun attachDisplay(holder: SurfaceHolder?) {
        runCatching { player?.setDisplay(holder) }
    }

    fun play() {
        val mediaPlayer = player ?: throw PlayerException("System MediaPlayer is not loaded")
        if (!isPrepared) throw PlayerException("System MediaPlayer is still preparing")
        mediaPlayer.start()
        isPlaying = true
    }

    fun pause() {
        val mediaPlayer = player ?: return
        if (isPrepared) mediaPlayer.pause()
        isPlaying = false
    }

    fun stop() {
        val mediaPlayer = player ?: return
        if (isPrepared) mediaPlayer.stop()
        isPlaying = false
        isPreparing = false
        isPrepared = false
    }

    fun seekTo(positionMs: Long) {
        val mediaPlayer = player ?: throw PlayerException("System MediaPlayer is not loaded")
        if (!isPrepared) throw PlayerException("System MediaPlayer is still preparing")
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) {
            mediaPlayer.seekTo(positionMs.coerceAtLeast(0L), MediaPlayer.SEEK_CLOSEST)
        } else {
            mediaPlayer.seekTo(positionMs.toInt().coerceIn(0, Int.MAX_VALUE))
        }
    }

    fun setVolume(volume: Float) {
        config = config?.copy(volume = volume)
        runCatching { player?.setVolume(volume, volume) }
    }

    fun setSpeed(speed: Float) {
        config = config?.copy(speed = speed)
        pendingSpeed = speed
        if (isPrepared && android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.M) {
            runCatching {
                player?.let { mediaPlayer ->
                    mediaPlayer.playbackParams = mediaPlayer.playbackParams.setSpeed(speed)
                }
            }.onFailure {
                throw PlayerException("System MediaPlayer rejected playback speed '$speed'")
            }
        } else if (android.os.Build.VERSION.SDK_INT < android.os.Build.VERSION_CODES.M) {
            throw PlayerException("System MediaPlayer speed control requires Android 6.0 or newer")
        }
    }

    fun durationMs(): Long = player?.duration?.toLong()?.takeIf { it >= 0L } ?: -1L

    fun positionMs(): Long = if (isPrepared) player?.currentPosition?.toLong() ?: 0L else 0L

    fun tracks(): JSONArray = JSONArray()

    fun release() {
        val mediaPlayer = player ?: return
        player = null
        listener = null
        config = null
        isPrepared = false
        isPreparing = false
        isPlaying = false
        runCatching {
            mediaPlayer.reset()
            mediaPlayer.release()
        }
    }

    override fun onPrepared(mediaPlayer: MediaPlayer) {
        if (player !== mediaPlayer) return
        isPreparing = false
        isPrepared = true
        config?.let { current ->
            if (current.startTimeMs > 0L) {
                if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) {
                    mediaPlayer.seekTo(current.startTimeMs, MediaPlayer.SEEK_CLOSEST)
                } else {
                    mediaPlayer.seekTo(current.startTimeMs.toInt().coerceIn(0, Int.MAX_VALUE))
                }
            }
            if (pendingSpeed != null && android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.M) {
                val speed = pendingSpeed ?: return
                runCatching { mediaPlayer.playbackParams = mediaPlayer.playbackParams.setSpeed(speed) }
            }
        }
        listener?.onSystemPrepared(this)
    }

    override fun onCompletion(mediaPlayer: MediaPlayer) {
        if (player !== mediaPlayer) return
        isPlaying = false
        listener?.onSystemCompletion(this)
    }

    override fun onError(mediaPlayer: MediaPlayer, what: Int, extra: Int): Boolean {
        if (player !== mediaPlayer) return true
        isPreparing = false
        isPlaying = false
        listener?.onSystemError(this, what, extra)
        return true
    }

    override fun onInfo(mediaPlayer: MediaPlayer, what: Int, extra: Int): Boolean {
        if (player !== mediaPlayer) return false
        when (what) {
            MediaPlayer.MEDIA_INFO_BUFFERING_START -> listener?.onSystemBuffering(this, true)
            MediaPlayer.MEDIA_INFO_BUFFERING_END -> listener?.onSystemBuffering(this, false)
            MediaPlayer.MEDIA_INFO_VIDEO_RENDERING_START -> listener?.onSystemBuffering(this, false)
        }
        return false
    }
}
