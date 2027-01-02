package io.darude.shelves;

import java.util.Arrays;
import java.util.Collections;

public final class ShelfLayoutTest {
    private static void check(boolean ok, String message) {
        if (!ok) throw new AssertionError(message);
    }

    private static final String LIST = "https://jot.example.com/";
    private static final String WORK = "https://projects.example.com/";

    private static void addPersonalGrains(ShelfLayout view) {
        view.addGrain("user:home", "one", "List", "jot", LIST);
        view.addGrain("user:home", "two", "List", "jot", "https://other.example.com/");
        view.addGrain("user:home", "three", "Projects", "projects", WORK);
        view.addGrain("user:home", "four", "Mail", "mail", "https://mail.example.com/");
    }

    public static void main(String[] args) {
        ShelfLayout home = new ShelfLayout();
        home.addFolder("user:family", "Family", Collections.singletonList(LIST));
        home.addFolder("user:shared", "Team", Arrays.asList(WORK, LIST));
        home.addFolder("user:empty", "Travel", Collections.emptyList());
        addPersonalGrains(home);
        check(home.summary().equals("3 shelves · 2 grains"), "exclude both filed grains");
        check(home.tiles.get(0).folder() && home.tiles.get(0).key.equals("user:family"), "folder intent");
        check(home.tiles.get(1).key.equals("user:shared"), "shared folder");
        check(home.tiles.get(2).label.equals("Travel"), "empty folder remains visible");
        ShelfLayout.Tile secondList = home.tiles.get(3);
        check(!secondList.folder() && secondList.id.equals("two") && secondList.key.equals("user:home"),
                "distinct grains keep separate targets even with identical labels and icons");
        check(home.tiles.get(4).id.equals("four"), "preserve home order");

        ShelfLayout named = new ShelfLayout();
        named.addGrain("user:family", "local-id", "Groceries", "jot", LIST);
        check(named.summary().equals("1 grain") && named.tiles.get(0).label.equals("Groceries")
                && named.tiles.get(0).id.equals("local-id"), "preserve the shelf-specific label and id");

        ShelfLayout unshared = new ShelfLayout();
        unshared.addFolder("user:family", "Renamed", Collections.singletonList(LIST));
        addPersonalGrains(unshared);
        check(unshared.summary().equals("1 shelf · 3 grains") && unshared.tiles.get(2).id.equals("three"),
                "only grains no longer on any shelf should return");
        ShelfLayout flat = new ShelfLayout();
        addPersonalGrains(flat);
        check(flat.summary().equals("4 grains"), "all loose grains with no shelves");
        System.out.println("Android shelf layout tests passed");
    }
}
