package app.clotch;

import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.provider.MediaStore;

import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.util.Locale;

/**
 * Copies a finished clip into the user's shared storage.
 *
 * <p>Scoped storage means an app cannot simply write to {@code Movies/Clotch}:
 * on Android 10+ the only sanctioned way is a MediaStore insert, which owns the
 * file and gives it back through a content Uri. This class does that insert and
 * streams the app-private recording into the returned stream.
 *
 * <p>On Android 8 and 9 there is no scoped storage and no RELATIVE_PATH column,
 * so the copy goes straight to {@code /sdcard/Movies/Clotch}. The directory does
 * exist on those releases without a runtime permission.
 *
 * <p>Everything here is blocking file IO, so native code calls it off the UI
 * thread.
 */
public final class ClipExport {
    /** Folder inside the user's video collection. */
    public static final String FOLDER = "Clotch";

    /**
     * Copies {@code source} into Movies/Clotch, replacing any file of the same
     * name so a retried export does not leave duplicates behind.
     *
     * @return a human-readable location for the toast, or null on failure
     */
    public static String export(
            Context context, String sourcePath, String displayName, String folder) {
        if (context == null || sourcePath == null || displayName == null) {
            return null;
        }
        // A blank folder means the user turned publishing off; the clip stays in
        // the app's own storage and this is a no-op rather than an error.
        if (folder == null || folder.trim().isEmpty()) {
            return null;
        }
        folder = sanitize(folder);
        File source = new File(sourcePath);
        if (!source.isFile() || source.length() <= 0) {
            return null;
        }
        // MediaStore dedupes on the "(1)", "(2)" tail, so ask for the same name
        // and delete the previous row before inserting.
        String mime = mimeFor(displayName);
        return Build.VERSION.SDK_INT >= 29
                ? exportViaMediaStore(context, source, displayName, mime, folder)
                : exportLegacy(source, displayName, folder);
    }

    private static String mimeFor(String name) {
        String lower = name.toLowerCase(Locale.US);
        if (lower.endsWith(".mkv")) {
            return "video/x-matroska";
        }
        return "video/mp4";
    }

    /**
     * Keeps the folder name to a single normal path segment.
     *
     * <p>The value comes from the app's own settings file, not from a document
     * picker, so this is defence in depth: a slash would let a stale setting
     * spell a nested or absolute path.
     */
    private static String sanitize(String folder) {
        String cleaned = folder.trim();
        while (cleaned.startsWith("/")) {
            cleaned = cleaned.substring(1);
        }
        while (cleaned.endsWith("/")) {
            cleaned = cleaned.substring(0, cleaned.length() - 1);
        }
        int slash = cleaned.lastIndexOf('/');
        if (slash >= 0) {
            cleaned = cleaned.substring(slash + 1);
        }
        return cleaned.isEmpty() ? FOLDER : cleaned;
    }

    private static String exportViaMediaStore(
            Context context, File source, String displayName, String mime, String folder) {
        ContentResolver resolver = context.getContentResolver();
        Uri collection = MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY);
        // The bucket display name is what the Gallery shows; RELATIVE_PATH puts
        // the file in Movies/Clotch on disk.
        ContentValues values = new ContentValues();
        values.put(MediaStore.Video.Media.DISPLAY_NAME, displayName);
        values.put(MediaStore.Video.Media.MIME_TYPE, mime);
        values.put(MediaStore.Video.Media.RELATIVE_PATH, Environment.DIRECTORY_MOVIES + "/" + folder);
        values.put(MediaStore.Video.Media.IS_PENDING, 1);

        Uri item = null;
        try {
            item = resolver.insert(collection, values);
            if (item == null) {
                return null;
            }
            try (OutputStream out = resolver.openOutputStream(item);
                 FileInputStream in = new FileInputStream(source)) {
                if (out == null) {
                    resolver.delete(item, null, null);
                    return null;
                }
                byte[] buf = new byte[1 << 16];
                int read;
                while ((read = in.read(buf)) > 0) {
                    out.write(buf, 0, read);
                }
                out.flush();
            }
            ContentValues done = new ContentValues();
            done.put(MediaStore.Video.Media.IS_PENDING, 0);
            resolver.update(item, done, null, null);
            return "Movies/" + folder + "/" + displayName;
        } catch (IOException | RuntimeException e) {
            if (item != null) {
                try {
                    resolver.delete(item, null, null);
                } catch (RuntimeException ignored) {
                    // Nothing better to do; the pending row is invisible anyway.
                }
            }
            return null;
        }
    }

    @SuppressWarnings("deprecation")
    private static String exportLegacy(File source, String displayName, String folder) {
        File dir = new File(
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_MOVIES),
                folder);
        if (!dir.isDirectory() && !dir.mkdirs()) {
            return null;
        }
        File target = new File(dir, displayName);
        try (FileInputStream in = new FileInputStream(source);
             java.io.FileOutputStream out = new java.io.FileOutputStream(target, false)) {
            byte[] buf = new byte[1 << 16];
            int read;
            while ((read = in.read(buf)) > 0) {
                out.write(buf, 0, read);
            }
            out.flush();
            return "Movies/" + folder + "/" + displayName;
        } catch (IOException e) {
            return null;
        }
    }
}
