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
import java.util.List;
import org.json.JSONObject;

public final class FolderActivity extends Screen {
    private String key, home;
    private boolean folder;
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
        folder = true;
        if (state != null && state.containsKey("child")) {
            home = key;
            key = state.getString("child");
        }
        if (android.os.Build.VERSION.SDK_INT >= 33)
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT, this::back);
    }

    @Override protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        if (home != null) out.putString("child", key);
    }

    @SuppressWarnings("deprecation")
    @Override public void onBackPressed() { back(); }

    private void back() {
        if (home == null) {
            finish();
            return;
        }
        key = home;
        home = null;
        render();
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

    @Override boolean showsShelves() { return folder && opening == null; }

    @Override void render() {
        JSONObject shelf = Shelves.read(this, key);
        if (!shelf.has("id")) {
            notice("This shelf is no longer available.");
            back();
            return;
        }
        page(false);
        // Dialog themes wrap their contents. Keep all three columns usable
        // even when the shelf name and labels are short.
        int width = Math.min(dp(440), (int) (getResources().getDisplayMetrics().widthPixels * .92));
        content.setMinimumWidth(width);
        if (home != null && !Shelves.row(this, home).has("id")) home = null;
        if (home != null) {
            TextView up = text(content, "‹  My grains", 15, BLUE);
            up.setContentDescription("Back to My grains");
            up.setMinHeight(dp(44));
            up.setGravity(Gravity.CENTER_VERTICAL);
            up.setOnClickListener(v -> back());
        }
        text(content, shelf.optString("name"), 22, INK);
        if (offline) text(content, "Offline · Showing saved shelf", 13, GRAY);
        ShelfLayout layout = Shelves.layout(this, key, shelf);
        List<ShelfLayout.Tile> items = layout.tiles;
        if (items.isEmpty()) text(content, "No grains to show yet.", 13, GRAY);
        else if (items.get(0).folder()) text(content, layout.summary(), 13, GRAY);
        else text(content, "Press and hold a grain to pin its shortcut.", 13, GRAY);
        GridLayout grid = new GridLayout(this);
        grid.setColumnCount(3);
        content.addView(grid);
        for (int i = 0; i < items.size(); i++) {
            ShelfLayout.Tile item = items.get(i);
            LinearLayout tile = new LinearLayout(this);
            tile.setOrientation(LinearLayout.VERTICAL);
            tile.setGravity(Gravity.CENTER_HORIZONTAL);
            tile.setPadding(dp(3), dp(12), dp(3), dp(8));
            ImageView image = new ImageView(this);
            if (item.folder()) {
                image.setImageResource(R.drawable.folder);
                tile.setContentDescription("Open shelf " + item.label);
            } else {
                Bitmap icon = Shelves.icon(shelf, item.icon);
                if (icon == null) image.setImageResource(R.drawable.icon);
                else image.setImageBitmap(icon);
            }
            tile.addView(image, dp(50), dp(50));
            TextView label = text(tile, item.label, 13, INK);
            label.setMaxLines(2);
            label.setGravity(Gravity.CENTER);
            label.setPadding(0, dp(5), 0, 0);
            label.setEllipsize(TextUtils.TruncateAt.END);
            if (item.folder()) {
                tile.setOnClickListener(v -> {
                    home = key;
                    key = item.key;
                    render();
                });
            } else {
                tile.setOnClickListener(v -> launch(item.id));
                tile.setOnLongClickListener(v -> {
                    JSONObject grain = Shelves.item(shelf, item.id);
                    if (!ShelfWidget.pinShortcut(this, key, shelf, grain))
                        notice("This launcher does not support pinned shortcuts.");
                    return true;
                });
            }
            GridLayout.LayoutParams params = new GridLayout.LayoutParams(
                    GridLayout.spec(i / 3), GridLayout.spec(i % 3, 1f));
            params.width = 0;
            grid.addView(tile, params);
        }
    }
}
