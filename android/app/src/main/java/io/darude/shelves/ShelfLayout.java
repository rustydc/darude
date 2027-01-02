package io.darude.shelves;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

// Presentation only. Keep the original home entries intact so moving a grain
// onto a named shelf never invalidates a pinned home shortcut.
final class ShelfLayout {
    static final class Tile {
        final String key, id, label, icon;

        Tile(String key, String id, String label, String icon) {
            this.key = key;
            this.id = id;
            this.label = label;
            this.icon = icon;
        }

        // The existing launcher intent opens the shelf for an empty item id.
        boolean folder() { return id.isEmpty(); }
    }

    final List<Tile> tiles = new ArrayList<>();
    private final Set<String> filed = new HashSet<>();
    private int folders;

    void addFolder(String key, String name, List<String> urls) {
        tiles.add(new Tile(key, "", name, ""));
        folders++;
        // IDs and labels are local to each shelf. The canonical grain URL
        // is the same in every entry for that grain.
        filed.addAll(urls);
    }

    void addGrain(String key, String id, String label, String icon, String url) {
        if (!filed.contains(url)) tiles.add(new Tile(key, id, label, icon));
    }

    String summary() {
        int grains = tiles.size() - folders;
        String count = grains + (grains == 1 ? " grain" : " grains");
        if (folders == 0) return count;
        return folders + (folders == 1 ? " shelf" : " shelves") + " · " + count;
    }
}
