package io.github.astartes_gaming.emuera

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import java.io.File

/**
 * Exposes a game's `emuera.config` (under `filesDir/games/<name>/emuera.config`) as a content URI,
 * so an external text editor chosen by the user can open and edit it. `editConfig` in MainActivity
 * builds URIs like `content://io.github.astartes_gaming.emuera.config/config/<name>`.
 */
class ConfigProvider : ContentProvider() {

    private lateinit var root: java.io.File

    override fun onCreate(): Boolean {
        root = context!!.filesDir
        return true
    }

    override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
                       selectionArgs: Array<out String>?, sortOrder: String?): Cursor? {
        val name = uri.lastPathSegment ?: throw IllegalArgumentException("Unknown uri $uri")
        val file = File(root, "games/$name/emuera.config")
        if (!file.exists()) throw java.io.FileNotFoundException("No config for $name")
        val cols = if (projection != null) {
            val kept = ArrayList<String>()
            for (p in projection) if (p.isNotEmpty()) kept.add(p)
            kept.toTypedArray()
        } else arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        return MatrixCursor(cols).apply {
            addRow(cols.map { c ->
                when (c) {
                    OpenableColumns.DISPLAY_NAME -> file.name
                    OpenableColumns.SIZE -> file.length().toString()
                    else -> ""
                }
            }.toTypedArray())
        }
    }

    override fun getType(uri: Uri): String? = "text/plain"

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(uri: Uri, values: ContentValues?, selection: String?,
                        selectionArgs: Array<out String>?): Int = 0

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val name = uri.lastPathSegment ?: throw IllegalArgumentException("Unknown uri $uri")
        val file = File(root, "games/$name/emuera.config")
        if (!file.exists()) throw IllegalArgumentException("No config for $name")
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_WRITE)
    }
}
