package io.darude.shelves;

import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.graphics.Bitmap;
import android.net.Uri;
import android.os.Bundle;
import android.text.TextUtils;
import android.view.Gravity;
import android.widget.GridLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import org.json.JSONArray;
import org.json.JSONObject;

public final class FolderActivity extends Screen {
    private String key;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Uri uri = getIntent().getData();
        if (uri == null || uri.getPathSegments().isEmpty()) { finish(); return; }
        key = uri.getLastPathSegment();
        String item = uri.getQueryParameter("item");
        if (item != null && !item.isEmpty()) {
            launch(item);
            return;
        }
        render();
        getWindow().setLayout(Math.min(dp(440), (int) (getResources().getDisplayMetrics().widthPixels * .92)), -2);
        refresh();
    }

    private void launch(String id) {
        JSONObject shelf = Shelves.read(this, key);
        JSONObject item = Shelves.item(shelf, id);
        if (item == null) {
            notice("This grain is no longer on the shelf.");
        } else try {
            startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(item.optString("url")))
                    .addCategory(Intent.CATEGORY_BROWSABLE).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } catch (ActivityNotFoundException unavailable) {
            notice("Install a browser to open this grain.");
        }
        finish();
    }

    private void refresh() {
        Shelves.IO.execute(() -> {
            boolean synced = Shelves.refresh(getApplicationContext(), key);
            runOnUiThread(() -> {
                if (isFinishing() || isDestroyed()) return;
                render();
                if (!synced) notice("Offline. Showing the last saved shelf.");
            });
        });
    }

    private void render() {
        JSONObject shelf = Shelves.read(this, key);
        if (!shelf.has("token")) {
            notice("This shelf is disconnected.");
            finish();
            return;
        }
        page(false);
        text(content, shelf.optString("name"), 22, INK);
        JSONArray items = Shelves.items(shelf);
        text(content, items.length() == 0 ? "No grains to show yet." :
                "Press and hold a grain to pin its shortcut.", 13, GRAY);
        GridLayout grid = new GridLayout(this);
        grid.setColumnCount(3);
        content.addView(grid);
        for (int i = 0; i < items.length(); i++) {
            JSONObject item = items.optJSONObject(i);
            LinearLayout tile = new LinearLayout(this);
            tile.setOrientation(LinearLayout.VERTICAL);
            tile.setGravity(Gravity.CENTER_HORIZONTAL);
            tile.setPadding(dp(3), dp(12), dp(3), dp(8));
            ImageView image = new ImageView(this);
            Bitmap icon = Shelves.icon(shelf, item);
            if (icon == null) image.setImageResource(R.drawable.icon);
            else image.setImageBitmap(icon);
            tile.addView(image, dp(50), dp(50));
            TextView label = text(tile, item.optString("label"), 13, INK);
            label.setMaxLines(2);
            label.setGravity(Gravity.CENTER);
            label.setPadding(0, dp(5), 0, 0);
            label.setEllipsize(TextUtils.TruncateAt.END);
            tile.setOnClickListener(v -> launch(item.optString("id")));
            tile.setOnLongClickListener(v -> {
                if (!ShelfWidget.pinShortcut(this, key, shelf, item))
                    notice("This launcher does not support pinned shortcuts.");
                return true;
            });
            GridLayout.LayoutParams params = new GridLayout.LayoutParams(
                    GridLayout.spec(i / 3), GridLayout.spec(i % 3, 1f));
            params.width = 0;
            grid.addView(tile, params);
        }
        action(content, "Refresh", false, v -> refresh());
    }
}
