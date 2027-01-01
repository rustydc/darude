package io.darude.shelves;

import android.content.Context;
import android.content.SharedPreferences;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.util.Base64;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import javax.net.ssl.HttpsURLConnection;

final class Shelves {
    // Serialize exchanges, refreshes and removals so an old response cannot
    // recreate a disconnected shelf. Only opaque local IDs leave the app.
    static final ExecutorService IO = Executors.newSingleThreadExecutor();

    static SharedPreferences store(Context c) {
        return c.getSharedPreferences("shelves", Context.MODE_PRIVATE);
    }

    static List<String> ids(Context c) {
        List<String> result = new ArrayList<>();
        for (String key : store(c).getAll().keySet())
            if (key.startsWith("shelf:")) result.add(key.substring(6));
        return result;
    }

    static JSONObject read(Context c, String key) {
        try {
            return new JSONObject(store(c).getString("shelf:" + key, "{}"));
        } catch (JSONException e) {
            return new JSONObject();
        }
    }

    static JSONArray items(JSONObject shelf) {
        JSONArray items = shelf.optJSONArray("items");
        return items == null ? new JSONArray() : items;
    }

    static JSONObject item(JSONObject shelf, String id) {
        JSONArray items = items(shelf);
        for (int i = 0; i < items.length(); i++) {
            JSONObject item = items.optJSONObject(i);
            if (item.optString("id").equals(id)) return item;
        }
        return null;
    }

    static Bitmap icon(JSONObject shelf, JSONObject item) {
        try {
            String encoded = shelf.getJSONObject("icons").getString(item.getString("icon"));
            byte[] data = Base64.decode(encoded, Base64.DEFAULT);
            BitmapFactory.Options bounds = new BitmapFactory.Options();
            bounds.inJustDecodeBounds = true;
            BitmapFactory.decodeByteArray(data, 0, data.length, bounds);
            if (bounds.outWidth > 256 || bounds.outHeight > 256) return null;
            // Keep a full 15-tile RemoteViews update below the Binder size limit.
            bounds.inJustDecodeBounds = false;
            bounds.inSampleSize = 1;
            while (Math.max(bounds.outWidth, bounds.outHeight) > 96 * bounds.inSampleSize)
                bounds.inSampleSize *= 2;
            return BitmapFactory.decodeByteArray(data, 0, data.length, bounds);
        } catch (IllegalArgumentException | JSONException e) {
            return null;
        }
    }

    static final class Revoked extends IOException {}

    private static JSONObject request(String origin, String method, String token)
            throws IOException, JSONException {
        String path = method.equals("POST") ? "/api/widget/pair" : "/api/widget";
        HttpsURLConnection conn = (HttpsURLConnection) new URL(origin + path).openConnection();
        conn.setInstanceFollowRedirects(false);
        conn.setConnectTimeout(8000);
        conn.setReadTimeout(12000);
        conn.setUseCaches(false);
        conn.setRequestMethod(method);
        conn.setRequestProperty("Authorization", "Bearer " + token);
        try {
            int status = conn.getResponseCode();
            if (status == 401 || status == 403) throw new Revoked();
            if (status < 200 || status >= 300) throw new IOException("Sync failed");
            try (InputStream stream = conn.getInputStream()) {
                ByteArrayOutputStream data = new ByteArrayOutputStream();
                byte[] buffer = new byte[8192];
                for (int n; (n = stream.read(buffer)) != -1;) {
                    if (data.size() + n > 4 * 1024 * 1024) throw new IOException("Shelf too large");
                    data.write(buffer, 0, n);
                }
                return new JSONObject(data.toString(StandardCharsets.UTF_8.name()));
            }
        } finally {
            conn.disconnect();
        }
    }

    static String connect(Context c, PairLink link) throws IOException, JSONException {
        JSONObject response = request(link.origin, "POST", link.code);
        String token = response.getString("token");
        if (!token.matches("[a-zA-Z0-9_-]{43}")) throw new IOException("Invalid token");
        String key = UUID.randomUUID().toString();
        JSONObject entry = new JSONObject().put("origin", link.origin).put("token", token)
                .put("id", response.getString("id")).put("name", response.getString("name"));
        store(c).edit().putString("shelf:" + key, entry.toString()).commit();
        RefreshJob.schedule(c);
        refresh(c, key);
        return key;
    }

    static void forget(Context c, String key) {
        store(c).edit().remove("shelf:" + key).commit();
        ShelfWidget.changed(c, key);
        RefreshJob.schedule(c);
    }

    static boolean disconnect(Context c, String key) {
        JSONObject entry = read(c, key);
        try {
            request(entry.getString("origin"), "DELETE", entry.getString("token"));
            return true;
        } catch (Revoked gone) {
            return true;
        } catch (IOException | JSONException e) {
            return false;
        } finally {
            forget(c, key);
        }
    }

    static boolean refresh(Context c, String key) {
        JSONObject entry = read(c, key);
        if (!entry.has("token")) return true;
        try {
            String origin = entry.getString("origin");
            JSONObject result = request(origin, "GET", entry.getString("token"));
            if (!entry.getString("id").equals(result.getString("id"))) throw new Revoked();
            JSONArray items = result.getJSONArray("items");
            for (int i = 0; i < items.length(); i++) {
                JSONObject item = items.getJSONObject(i);
                if (!PairLink.grain(origin, item.getString("url")) || item.getString("label").isEmpty()
                        || item.getString("id").isEmpty()) throw new IOException("Invalid item");
            }
            entry.put("items", items).put("icons", result.getJSONObject("icons"))
                    .put("name", result.getString("name")).put("updated", System.currentTimeMillis());
            store(c).edit().putString("shelf:" + key, entry.toString()).commit();
            ShelfWidget.changed(c, key);
            return true;
        } catch (Revoked revoked) {
            forget(c, key);
            return true;
        } catch (IOException | JSONException unavailable) {
            return false; // Keep the last successful projection during transient network failures.
        }
    }
}
