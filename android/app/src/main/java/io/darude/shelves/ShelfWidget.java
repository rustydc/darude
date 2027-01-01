package io.darude.shelves;

import android.app.PendingIntent;
import android.appwidget.AppWidgetManager;
import android.appwidget.AppWidgetProvider;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ShortcutInfo;
import android.content.pm.ShortcutManager;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Rect;
import android.graphics.drawable.Icon;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.widget.RemoteViews;
import org.json.JSONArray;
import org.json.JSONObject;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.UUID;

public final class ShelfWidget extends AppWidgetProvider {
    private static final String PIN = "io.darude.PIN", REFRESH = "io.darude.REFRESH";

    static String binding(Context c, int id) {
        return Shelves.store(c).getString("widget:" + id, "");
    }

    static boolean bind(Context c, int id, String key) {
        AppWidgetManager manager = AppWidgetManager.getInstance(c);
        for (int owned : manager.getAppWidgetIds(new ComponentName(c, ShelfWidget.class))) {
            if (owned == id && Shelves.read(c, key).has("token")) {
                Shelves.store(c).edit().putString("widget:" + id, key).apply();
                draw(c, manager, id);
                return true;
            }
        }
        return false;
    }

    static boolean pin(Context c, String key) {
        AppWidgetManager manager = AppWidgetManager.getInstance(c);
        if (!manager.isRequestPinAppWidgetSupported()) return false;
        // The system fills in EXTRA_APPWIDGET_ID after launcher consent.
        Intent accepted = new Intent(c, ShelfWidget.class).setAction(PIN)
                .setData(Uri.parse("shelf-pin:" + UUID.randomUUID())).putExtra("key", key);
        int flags = PendingIntent.FLAG_ONE_SHOT | (Build.VERSION.SDK_INT >= 31 ? PendingIntent.FLAG_MUTABLE : 0);
        return manager.requestPinAppWidget(new ComponentName(c, ShelfWidget.class), null,
                PendingIntent.getBroadcast(c, 0, accepted, flags));
    }

    @Override public void onReceive(Context c, Intent request) {
        String key = request.getStringExtra("key");
        if (PIN.equals(request.getAction())) {
            bind(c, request.getIntExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, -1), key);
        } else if (REFRESH.equals(request.getAction())) {
            PendingResult pending = goAsync();
            Shelves.IO.execute(() -> {
                try { Shelves.refresh(c, key); }
                finally { pending.finish(); }
            });
        } else super.onReceive(c, request);
    }

    @Override public void onUpdate(Context c, AppWidgetManager manager, int[] ids) {
        for (int id : ids) draw(c, manager, id);
        RefreshJob.schedule(c);
    }

    @Override public void onAppWidgetOptionsChanged(Context c, AppWidgetManager manager, int id, Bundle options) {
        draw(c, manager, id);
    }

    @Override public void onDeleted(Context c, int[] ids) {
        for (int id : ids) Shelves.store(c).edit().remove("widget:" + id).apply();
    }

    static void changed(Context c, String key) {
        AppWidgetManager manager = AppWidgetManager.getInstance(c);
        for (int id : manager.getAppWidgetIds(new ComponentName(c, ShelfWidget.class)))
            if (binding(c, id).equals(key)) draw(c, manager, id);
        updateShortcuts(c, key);
    }

    static Intent open(Context c, String key, String item) {
        return new Intent(c, FolderActivity.class).setAction(Intent.ACTION_VIEW)
                .setData(new Uri.Builder().scheme("shelf").authority("local")
                        .appendPath(key).appendQueryParameter("item", item).build());
    }

    private static PendingIntent tap(Context c, String key, String item) {
        return PendingIntent.getActivity(c, 0, open(c, key, item), PendingIntent.FLAG_IMMUTABLE);
    }

    private static ShortcutInfo shortcut(Context c, String key, JSONObject shelf, JSONObject item) {
        String id = item.optString("id");
        Bitmap image = Shelves.icon(shelf, item);
        return new ShortcutInfo.Builder(c, key + "/" + id)
                .setShortLabel(item.optString("label"))
                .setIcon(image == null ? Icon.createWithResource(c, R.drawable.icon) : Icon.createWithBitmap(image))
                .setIntent(open(c, key, id)).build();
    }

    static boolean pinShortcut(Context c, String key, JSONObject shelf, JSONObject item) {
        ShortcutManager manager = c.getSystemService(ShortcutManager.class);
        return manager.isRequestPinShortcutSupported() &&
                manager.requestPinShortcut(shortcut(c, key, shelf, item), null);
    }

    private static void updateShortcuts(Context c, String key) {
        ShortcutManager manager = c.getSystemService(ShortcutManager.class);
        JSONObject shelf = Shelves.read(c, key);
        List<ShortcutInfo> changes = new ArrayList<>();
        for (ShortcutInfo old : manager.getPinnedShortcuts()) {
            if (!old.getId().startsWith(key + "/")) continue;
            JSONObject item = Shelves.item(shelf, old.getId().substring(key.length() + 1));
            if (item == null) {
                if (old.isEnabled()) manager.disableShortcuts(Collections.singletonList(old.getId()), "Removed from shelf");
            } else {
                if (!old.isEnabled()) manager.enableShortcuts(Collections.singletonList(old.getId()));
                changes.add(shortcut(c, key, shelf, item));
            }
        }
        if (!changes.isEmpty()) manager.updateShortcuts(changes);
    }

    private static Bitmap preview(JSONObject shelf, JSONArray items) {
        Bitmap tile = Bitmap.createBitmap(192, 192, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(tile);
        Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG | Paint.FILTER_BITMAP_FLAG);
        paint.setColor(0xEEF6F8FF);
        canvas.drawRoundRect(0, 0, 192, 192, 50, 50, paint);
        for (int i = 0; i < 4; i++) {
            int x = 19 + i % 2 * 82, y = 19 + i / 2 * 82;
            Bitmap image = i < items.length() ? Shelves.icon(shelf, items.optJSONObject(i)) : null;
            if (image != null) canvas.drawBitmap(image, null, new Rect(x, y, x + 72, y + 72), paint);
            else {
                paint.setColor(0xFFDDE6F8);
                canvas.drawRoundRect(x, y, x + 72, y + 72, 19, 19, paint);
            }
        }
        return tile;
    }

    private static void draw(Context c, AppWidgetManager manager, int id) {
        String key = binding(c, id);
        JSONObject shelf = Shelves.read(c, key);
        JSONArray items = Shelves.items(shelf);
        Bundle options = manager.getAppWidgetOptions(id);
        int width = options.getInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH);
        int height = options.getInt(AppWidgetManager.OPTION_APPWIDGET_MIN_HEIGHT);
        String title = shelf.optString("name", "Choose shelf");
        String pkg = c.getPackageName();
        if (width < 150 || height < 106 || items.length() == 0) {
            RemoteViews view = new RemoteViews(pkg, R.layout.compact);
            view.setTextViewText(R.id.title, title);
            if (shelf.has("token")) {
                view.setImageViewBitmap(R.id.icon, preview(shelf, items));
                view.setOnClickPendingIntent(R.id.panel, tap(c, key, ""));
            } else {
                Intent choose = new Intent(c, MainActivity.class).setAction(AppWidgetManager.ACTION_APPWIDGET_CONFIGURE)
                        .putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, id);
                view.setOnClickPendingIntent(R.id.panel, PendingIntent.getActivity(c, id, choose,
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT));
            }
            manager.updateAppWidget(id, view);
            return;
        }
        RemoteViews view = new RemoteViews(pkg, R.layout.expanded);
        int cols = Math.min(5, (width - 18) / 64);
        int rows = Math.min(3, Math.max(1, (height - 48) / 58));
        int shown = Math.min(cols * rows, items.length());
        int extra = items.length() - shown;
        view.setTextViewText(R.id.title, title + (extra > 0 ? "   +" + extra : "") + "  ›");
        view.setOnClickPendingIntent(R.id.title, tap(c, key, ""));
        Intent refresh = new Intent(c, ShelfWidget.class).setAction(REFRESH).putExtra("key", key);
        view.setOnClickPendingIntent(R.id.refresh, PendingIntent.getBroadcast(c, id, refresh,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE));
        view.removeAllViews(R.id.rows);
        for (int offset = 0; offset < shown; offset += cols) {
            RemoteViews row = new RemoteViews(pkg, R.layout.row);
            for (int n = offset; n < offset + cols; n++) {
                RemoteViews cell = new RemoteViews(pkg, R.layout.tile);
                if (n < shown) {
                    JSONObject item = items.optJSONObject(n);
                    cell.setTextViewText(R.id.title, item.optString("label"));
                    Bitmap image = Shelves.icon(shelf, item);
                    if (image != null) cell.setImageViewBitmap(R.id.icon, image);
                    cell.setOnClickPendingIntent(R.id.panel, tap(c, key, item.optString("id")));
                } else cell.setViewVisibility(R.id.panel, android.view.View.INVISIBLE);
                row.addView(R.id.row, cell);
            }
            view.addView(R.id.rows, row);
        }
        manager.updateAppWidget(id, view);
    }
}
