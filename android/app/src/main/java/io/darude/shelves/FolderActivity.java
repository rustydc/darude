package io.darude.shelves;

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
    private GrainLauncher opening;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Uri uri = getIntent().getData();
        if (uri == null || uri.getPathSegments().isEmpty()) { finish(); return; }
        if (CallService.ANSWER.equals(getIntent().getAction())) {
            page(false);
            text(content, "Opening call…", 16, INK);
            CallService.answer(this, getIntent());
            return;
        }
        key = uri.getLastPathSegment();
        String item = uri.getQueryParameter("item");
        if (item != null && !item.isEmpty()) {
            page(false);
            text(content, "Opening grain…", 16, INK);
            launch(item);
            return;
        }
        render();
        getWindow().setLayout(Math.min(dp(440), (int) (getResources().getDisplayMetrics().widthPixels * .92)), -2);
        refresh();
    }

    private void launch(String id) {
        if (opening != null) return;
        JSONObject item = Shelves.item(Shelves.row(this, key), id);
        String url = item == null ? "" : item.optString("url");
        String origin = Shelves.store(this).getString("origin", "");
        if (!Shelves.signedIn(this) || !SignIn.grain(origin, url)) {
            notice("This grain is no longer on the shelf.");
            finish();
            return;
        }
        openBrowser(url);
    }

    void openBrowser(String url) {
        opening = new GrainLauncher(this, Uri.parse(url));
        opening.start();
    }

    @Override protected void onStop() {
        // Hold the browser session through launch. Never open a second
        // window if the user left before a slow browser finished binding.
        if (key == null) finish();
        if (opening != null) {
            opening.close();
            finish();
        }
        super.onStop();
    }

    @Override protected void onDestroy() {
        if (opening != null) opening.close();
        super.onDestroy();
    }

    private void refresh() {
        Shelves.IO.execute(() -> {
            boolean synced = Shelves.refresh(getApplicationContext());
            runOnUiThread(() -> {
                if (isFinishing() || isDestroyed() || opening != null) return;
                render();
                if (!synced) notice("Offline. Showing the last saved shelf.");
            });
        });
    }

    private void render() {
        JSONObject shelf = Shelves.read(this, key);
        if (!shelf.has("id")) {
            notice("This shelf is no longer available.");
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
