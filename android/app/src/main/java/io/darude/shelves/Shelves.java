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
import java.util.HashSet;
import java.util.List;
import java.util.Set;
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

    static boolean signedIn(Context c) {
        return store(c).contains("token");
    }

    static List<String> ids(Context c) {
        List<String> result = new ArrayList<>();
        try {
            JSONArray index = new JSONArray(store(c).getString("order", "[]"));
            for (int i = 0; i < index.length(); i++) result.add(index.getString(i));
        } catch (JSONException ignored) {}
        return result;
    }

    static JSONObject row(Context c, String key) {
        try {
            return new JSONObject(store(c).getString("shelf:" + key, "{}"));
        } catch (JSONException e) {
            return new JSONObject();
        }
    }

    static JSONObject read(Context c, String key) {
        if (!signedIn(c)) return new JSONObject();
        JSONObject shelf = row(c, key);
        try {
            shelf.put("icons", new JSONObject(store(c).getString("icons", "{}")));
        } catch (JSONException ignored) {}
        return shelf;
    }

    static JSONArray items(JSONObject shelf) {
        JSONArray items = shelf.optJSONArray("items");
        return items == null ? new JSONArray() : items;
    }

    static ShelfLayout layout(Context c, String key, JSONObject shelf) {
        ShelfLayout layout = new ShelfLayout();
        if ("home".equals(shelf.optString("id"))) {
            // All current named shelves are top-level. Only group entries in
            // this device's already-authorized snapshot, even when offline.
            for (String child : ids(c)) {
                if (child.equals(key)) continue;
                JSONObject folder = row(c, child);
                if (!folder.has("id")) continue;
                JSONArray contents = items(folder);
                List<String> urls = new ArrayList<>(contents.length());
                for (int i = 0; i < contents.length(); i++)
                    urls.add(contents.optJSONObject(i).optString("url"));
                layout.addFolder(child, folder.optString("name"), urls);
            }
        }
        JSONArray items = items(shelf);
        for (int i = 0; i < items.length(); i++) {
            JSONObject item = items.optJSONObject(i);
            layout.addGrain(key, item.optString("id"), item.optString("label"),
                    item.optString("icon"), item.optString("url"));
        }
        return layout;
    }

    static JSONObject item(JSONObject shelf, String id) {
        JSONArray items = items(shelf);
        for (int i = 0; i < items.length(); i++) {
            JSONObject item = items.optJSONObject(i);
            if (item.optString("id").equals(id)) return item;
        }
        return null;
    }

    static Bitmap icon(JSONObject shelf, String icon) {
        try {
            String encoded = shelf.getJSONObject("icons").getString(icon);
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

    private static JSONObject request(String origin, String method, String token, JSONObject body)
            throws IOException, JSONException {
        String path = body == null ? "/api/launcher" : "/api/launcher/token";
        return request(origin, method, token, body, path, 12000);
    }

    static JSONObject request(String origin, String method, String token, JSONObject body,
                              String path, int timeout) throws IOException, JSONException {
        HttpsURLConnection conn = open(origin, method, token, path, timeout);
        try {
            if (body != null) {
                conn.setDoOutput(true);
                conn.setRequestProperty("Content-Type", "application/json");
                try (java.io.OutputStream stream = conn.getOutputStream()) {
                    stream.write(body.toString().getBytes(StandardCharsets.UTF_8));
                }
            }
            return response(conn);
        } finally {
            conn.disconnect();
        }
    }

    private static HttpsURLConnection open(String origin, String method, String token, String path,
                                            int timeout) throws IOException {
        HttpsURLConnection conn = (HttpsURLConnection) new URL(origin + path).openConnection();
        conn.setInstanceFollowRedirects(false);
        conn.setConnectTimeout(8000);
        conn.setReadTimeout(timeout);
        conn.setUseCaches(false);
        conn.setRequestMethod(method);
        if (token != null) conn.setRequestProperty("Authorization", "Bearer " + token);
        return conn;
    }

    private static JSONObject response(HttpsURLConnection conn) throws IOException, JSONException {
        int status = conn.getResponseCode();
        if (status == 401 || status == 403) throw new Revoked();
        if (status < 200 || status >= 300) throw new IOException("Sync failed");
        try (InputStream stream = conn.getInputStream()) {
            ByteArrayOutputStream data = new ByteArrayOutputStream();
            byte[] buffer = new byte[8192];
            for (int n; (n = stream.read(buffer)) != -1;) {
                if (data.size() + n > 4 * 1024 * 1024) throw new IOException("Shelves too large");
                data.write(buffer, 0, n);
            }
            return new JSONObject(data.toString(StandardCharsets.UTF_8.name()));
        }
    }

    static void connect(Context c, String origin, String verifier, String code)
            throws IOException, JSONException {
        JSONObject body = new JSONObject().put("code", code).put("verifier", verifier);
        JSONObject response = request(origin, "POST", null, body);
        String token = response.getString("token");
        if (!token.matches("[a-zA-Z0-9_-]{43}")) throw new IOException("Invalid token");
        CallService.disable(c);
        store(c).edit().putString("origin", origin).putString("token", token)
                .putString("handle", response.getString("handle"))
                .putString("namespace", UUID.randomUUID().toString()).commit();
        RefreshJob.schedule(c);
    }

    // An account switch must never point a previous widget or pinned shortcut
    // at a different server's data. Keep widget IDs so they can be reconfigured.
    static void forget(Context c) {
        CallService.disable(c);
        List<String> keys = new ArrayList<>();
        // Also clear any cached rows from the single-shelf preview.
        for (String key : store(c).getAll().keySet())
            if (key.startsWith("shelf:")) keys.add(key.substring(6));
        SharedPreferences.Editor edit = store(c).edit().remove("origin").remove("token")
                .remove("namespace").remove("handle").remove("icons").remove("order").remove("etag");
        for (String key : keys) edit.remove("shelf:" + key);
        edit.commit();
        for (String key : keys) ShelfWidget.changed(c, key);
        RefreshJob.schedule(c);
    }

    static boolean disconnect(Context c) {
        SharedPreferences prefs = store(c);
        try {
            if (signedIn(c)) request(prefs.getString("origin", ""), "DELETE", prefs.getString("token", ""), null);
            return true;
        } catch (Revoked gone) {
            return true;
        } catch (IOException | JSONException e) {
            return false;
        } finally {
            forget(c);
        }
    }

    // Fetch and publish one consistent snapshot for every widget. Access
    // losses remove only the affected shelves. Network errors keep the cache.
    static boolean refresh(Context c) {
        SharedPreferences prefs = store(c);
        if (!signedIn(c)) {
            forget(c);
            return true;
        }
        try {
            String origin = prefs.getString("origin", "");
            HttpsURLConnection conn = open(origin, "GET", prefs.getString("token", ""), "/api/launcher", 12000);
            JSONObject result;
            String tag;
            try {
                String previous = prefs.getString("etag", null);
                if (previous != null && prefs.contains("order")) {
                    conn.setRequestProperty("If-None-Match", previous);
                    if (conn.getResponseCode() == HttpsURLConnection.HTTP_NOT_MODIFIED) return true;
                }
                result = response(conn);
                tag = conn.getHeaderField("ETag");
            } finally {
                conn.disconnect();
            }
            JSONArray shelves = result.getJSONArray("shelves");
            String icons = result.getJSONObject("icons").toString();
            boolean newIcons = !icons.equals(prefs.getString("icons", ""));
            JSONArray order = new JSONArray();
            Set<String> seen = new HashSet<>();
            Set<String> removed = new HashSet<>(ids(c));
            Set<String> changed = new HashSet<>();
            SharedPreferences.Editor edit = prefs.edit();
            for (int n = 0; n < shelves.length(); n++) {
                JSONObject shelf = shelves.getJSONObject(n);
                String id = shelf.getString("id");
                if (!id.matches("[a-zA-Z0-9_-]{1,100}") || shelf.getString("name").isEmpty())
                    throw new IOException("Invalid shelf");
                String key = prefs.getString("namespace", "") + ":" + id;
                if (!seen.add(key)) throw new IOException("Duplicate shelf");
                JSONArray items = shelf.getJSONArray("items");
                for (int i = 0; i < items.length(); i++) {
                    JSONObject item = items.getJSONObject(i);
                    if (!SignIn.grain(origin, item.getString("url")) || item.getString("label").isEmpty()
                            || !item.getString("id").matches("[a-zA-Z0-9_-]{1,100}"))
                        throw new IOException("Invalid item");
                }
                removed.remove(key);
                order.put(key);
                String data = shelf.toString();
                if (newIcons || !data.equals(prefs.getString("shelf:" + key, ""))) {
                    edit.putString("shelf:" + key, data);
                    changed.add(key);
                }
            }
            for (String key : removed) edit.remove("shelf:" + key);
            // Only acknowledge a validator after the entire snapshot has passed validation.
            boolean reordered = !order.toString().equals(prefs.getString("order", ""));
            edit.putString("etag", tag).putString("handle", result.getString("handle"))
                    .putString("icons", icons).putString("order", order.toString()).commit();
            changed.addAll(removed);
            for (String key : changed) ShelfWidget.changed(c, key);
            // A rename, move or share can change the visible home grid even
            // when the server's flat home row and its shortcuts didn't change.
            String home = prefs.getString("namespace", "") + ":home";
            if (seen.contains(home) && !changed.contains(home) && (reordered || !changed.isEmpty()))
                ShelfWidget.redraw(c, home);
            return true;
        } catch (Revoked revoked) {
            forget(c);
            return true;
        } catch (IOException | JSONException unavailable) {
            return false;
        }
    }
}
