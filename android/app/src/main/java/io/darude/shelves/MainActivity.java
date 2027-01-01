package io.darude.shelves;

import android.app.AlertDialog;
import android.appwidget.AppWidgetManager;
import android.content.Intent;
import android.os.Bundle;
import android.text.InputType;
import android.widget.EditText;
import android.widget.LinearLayout;
import org.json.JSONObject;

public final class MainActivity extends Screen {
    private int widget = AppWidgetManager.INVALID_APPWIDGET_ID;
    private boolean linking;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Intent intent = getIntent();
        if (AppWidgetManager.ACTION_APPWIDGET_CONFIGURE.equals(intent.getAction())) {
            setResult(RESULT_CANCELED);
            widget = intent.getIntExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, -1);
        }
        String link = null;
        if (Intent.ACTION_VIEW.equals(intent.getAction()) && intent.getData() != null
                && intent.getData().isHierarchical() && "pair".equals(intent.getData().getHost())) {
            link = intent.getData().getQueryParameter("link");
            intent.setData(null);
        }
        if (link != null) confirm(link);
    }

    @Override protected void onStart() {
        super.onStart();
        // A refresh or disconnect can change the list while the app is away.
        render();
    }

    private void render() {
        page(true);
        // Let the user see their shelves before focusing the pairing field.
        content.setFocusableInTouchMode(true);
        content.requestFocus();
        boolean configure = widget != AppWidgetManager.INVALID_APPWIDGET_ID;
        text(content, "DARUDE", 14, BLUE).setLetterSpacing(0.14f);
        text(content, configure ? "Choose a shelf" : "Your shelves", 30, INK);
        text(content, "Use a small widget as a folder, or resize it to open grains with one tap.", 16, GRAY);
        for (String key : Shelves.ids(this)) {
            JSONObject shelf = Shelves.read(this, key);
            LinearLayout card = new LinearLayout(this);
            card.setOrientation(LinearLayout.VERTICAL);
            card.setPadding(dp(16), dp(16), dp(16), dp(16));
            card.setBackground(rounded(0xFFFFFFFF, 20));
            LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(-1, -2);
            params.topMargin = dp(12);
            content.addView(card, params);
            text(card, shelf.optString("name"), 21, INK);
            text(card, shelf.optString("origin"), 13, GRAY);
            if (configure) {
                action(card, "Use this shelf", true, v -> {
                    if (ShelfWidget.bind(this, widget, key)) {
                        setResult(RESULT_OK, new Intent().putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, widget));
                        finish();
                    } else notice("Choose a widget from your home screen again.");
                });
            } else {
                action(card, "Add to home screen", true, v -> {
                    if (!ShelfWidget.pin(this, key))
                        notice("Press and hold your home screen, choose Widgets, then Darude Shelves.");
                });
                action(card, "Open shelf", false, v -> startActivity(ShelfWidget.open(this, key, "")));
                action(card, "Disconnect", false, v -> disconnect(key, shelf.optString("name")));
            }
        }
        text(content, "Connect a shelf", 20, INK).setPadding(0, dp(28), 0, dp(8));
        text(content, "In Darude, open the shelf menu and choose Android home screen → Pair device. Open the link on this phone or paste it below.", 15, GRAY);
        EditText input = new EditText(this);
        input.setHint("One-time pairing link");
        input.setSingleLine();
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        input.setImportantForAutofill(android.view.View.IMPORTANT_FOR_AUTOFILL_NO);
        input.setSaveEnabled(false);
        content.addView(input);
        action(content, linking ? "Connecting…" : "Connect", false, v -> confirm(input.getText().toString()))
                .setEnabled(!linking);
    }

    private void confirm(String link) {
        if (linking) return;
        final PairLink parsed;
        try {
            parsed = new PairLink(link);
        } catch (IllegalArgumentException badLink) {
            notice("Paste the complete HTTPS pairing link from your shelf.");
            return;
        }
        new AlertDialog.Builder(this).setTitle("Connect to " + parsed.origin + "?")
                .setMessage("This phone will store the shelf name, labels, icons and links. Grains open using your browser account.")
                .setNegativeButton("Cancel", null).setPositiveButton("Connect", (d, i) -> connect(parsed)).show();
    }

    private void connect(PairLink link) {
        linking = true;
        render();
        Shelves.IO.execute(() -> {
            String error = null;
            try {
                String id = Shelves.connect(getApplicationContext(), link);
                if (!Shelves.read(this, id).has("updated"))
                    error = "Couldn’t load the shelf. Open it again to refresh.";
            } catch (Shelves.Revoked expired) {
                error = "Link expired or already used. Create another link in Darude.";
            } catch (Exception unavailable) {
                error = "Couldn’t connect. Check the server and your connection.";
            }
            final String message = error;
            runOnUiThread(() -> {
                if (isDestroyed()) return;
                linking = false;
                render();
                if (message != null) notice(message);
            });
        });
    }

    private void disconnect(String key, String name) {
        new AlertDialog.Builder(this).setTitle("Disconnect " + name + "?")
                .setMessage("Widgets and shortcuts on this phone will stop working.")
                .setNegativeButton("Cancel", null).setPositiveButton("Disconnect", (dialog, i) ->
                        Shelves.IO.execute(() -> {
                            boolean revoked = Shelves.disconnect(getApplicationContext(), key);
                            runOnUiThread(() -> {
                                if (isDestroyed()) return;
                                render();
                                if (!revoked) notice("Removed locally. Disconnect the device in Darude when online.");
                            });
                        })).show();
    }
}
