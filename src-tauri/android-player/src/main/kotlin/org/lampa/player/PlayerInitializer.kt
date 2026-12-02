package org.lampa.player

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri

/**
 * Registers the player lifecycle observer before the Tauri Activity starts.
 * Rust is not called here because ContentProviders are created before the
 * embedding necessarily loads its native library; the first Activity resume
 * performs the JNI handshake instead.
 */
class PlayerInitializer : ContentProvider() {
    override fun onCreate(): Boolean {
        context?.let {
            com.brouken.player.App.initializeEmbedded(it)
            NativePlayer.initialize(it)
        }
        return true
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null

    override fun getType(uri: Uri): String? = null

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0
}
