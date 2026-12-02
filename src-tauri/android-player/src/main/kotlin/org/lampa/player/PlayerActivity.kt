package org.lampa.player

import android.content.Intent
import android.os.Bundle
import com.brouken.player.PlayerActivity as ReferencePlayerActivity

/** Full ARX/Just Plus player UI; NativePlayer only observes and controls it. */
open class PlayerActivity : ReferencePlayerActivity() {
    internal var playbackGeneration: Int = -1
        private set

    override fun onCreate(savedInstanceState: Bundle?) {
        playbackGeneration = savedInstanceState?.getInt(EXTRA_GENERATION, -1)
            ?: intent.getIntExtra(EXTRA_GENERATION, -1)
        if (playbackGeneration >= 0) NativePlayer.attachActivity(this, playbackGeneration)
        super.onCreate(savedInstanceState)
        // onStart builds the reference player after onCreate returns.
        if (playbackGeneration >= 0) NativePlayer.attachActivity(this, playbackGeneration)
    }

    override fun onNewIntent(intent: Intent) {
        if (!intent.hasExtra(EXTRA_GENERATION)) {
            NativePlayer.releaseForExternalIntent(this)
        }
        playbackGeneration = intent.getIntExtra(EXTRA_GENERATION, -1)
        if (intent.hasExtra(EXTRA_GENERATION) && !NativePlayer.attachActivity(this, playbackGeneration)) {
            finish()
            return
        }
        super.onNewIntent(intent)
        // The reference implementation may release and rebuild its player while
        // processing this intent, so reattach to the newly created instance.
        if (playbackGeneration >= 0) NativePlayer.attachActivity(this, playbackGeneration)
    }

    override fun onDestroy() {
        super.onDestroy()
        if (playbackGeneration >= 0) NativePlayer.detachActivity(this, playbackGeneration)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putInt(EXTRA_GENERATION, playbackGeneration)
        super.onSaveInstanceState(outState)
    }

    companion object {
        const val EXTRA_GENERATION = ReferencePlayerActivity.EXTRA_LAMPA_GENERATION
    }
}
