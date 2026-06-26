@0xb7d2e9f4a1c8530e;
# mealie.v1 — capnp wrapper around Mealie's REST API
# (https://mealie.io), focused on the shopping-list surface (the
# "shared grocery list" use case) plus the recipe → list bridge that
# makes Mealie more than a checklist.
#
# Wire model: grain-per-household. The grain IS one Mealie instance
# (one bundled SQLite DB, one household), and the bridge authenticates
# to it as a SINGLE account — the household account — via a Bearer
# token it mints at boot (password login, refreshed on 401). Unlike the
# memos/miniflux bridges (which stamp X-Darude-Username on a patched
# upstream), Mealie has no proxy-trust hook and its Python image isn't
# rebuilt from source here, so the bridge holds the token instead. The
# consequence is the same single-account shape miniflux already uses:
# every cap-holder operates on the one household's lists.
#
# Authority model: this is a SHARED grain — you, your partner, and any
# bound agent all act on the same household shopping list (exactly the
# Google-Keep "one shared grocery list" shape). The read/write split is
# the CAP's, enforced in the bridge from the grant's rights:
#   read  → list/get lists + items, search/get recipes.
#   write → create/delete lists, add/update/check/delete items, add a
#           recipe's ingredients to a list, import a recipe by URL.
# Severing the cap from the shell's capabilities tab cuts access at the
# next call — the same broker machinery as any other grain. Per-call
# attribution still lives in the darude audit log (every call crosses a
# caretaker), even though Mealie itself sees one account.
#
# Egress: importRecipeUrl fetches an arbitrary user/agent-supplied page
# and scrapes a recipe from it. Mealie's Python httpx honors the
# HTTPS_PROXY the supervisor injects, so that fetch rides the per-grain
# forward proxy (host allowlist, SSRF block, net.egress audit) — the
# same egress-as-a-held-capability story as miniflux, with the manifest's
# `requires.net.egress: true` the whole wiring.

using ChangeListener = import "/change-listener.capnp".ChangeListener;
using ChangeSubscription = import "/change-listener.capnp".Subscription;

interface MealieV1 {
  # === Shopping lists ===

  # All shopping lists in the household (summaries — `items` is empty;
  # call getList for the contents). Lightweight enough that paging isn't
  # exposed; Mealie caps the page server-side.
  listLists @0 () -> (lists :List(ShoppingList));

  # One shopping list by id, WITH its items (the grocery list itself).
  # Errors "not found" if no such list in the household.
  getList @1 (id :Text) -> (list :ShoppingList);

  # Create a new shopping list (e.g. "Groceries", "Costco run").
  createList @2 (name :Text) -> (list :ShoppingList);

  # Delete a shopping list and everything on it.
  deleteList @3 (id :Text) -> ();

  # === Items (the checkboxes) ===

  # Add an item to a list. The Keep-style path: put free text in `note`
  # ("2 lbs apples", "milk") and leave the rest default. Returns the
  # created item.
  addItem @4 (req :AddItemRequest) -> (item :Item);

  # Update fields of an existing item. `updateMask` selects which fields
  # actually change (mirrors the memos bridge): allowed values are
  # "note", "quantity", "checked", "position", "label". The bridge does
  # a read-modify-write so Mealie's required-field validation is
  # satisfied without the caller round-tripping a full item.
  updateItem @5 (req :UpdateItemRequest) -> (item :Item);

  # Check / uncheck one item — the single most common grocery action
  # ("got the milk"). Convenience wrapper over updateItem.
  setItemChecked @6 (id :Text, checked :Bool) -> (item :Item);

  # Remove one item from its list.
  deleteItem @7 (id :Text) -> ();

  # === Recipe → list (what makes this more than a checklist) ===

  # Expand a recipe's ingredients onto a shopping list ("everything for
  # Thursday's chicken parm"). `scale` multiplies quantities (0 → 1×).
  # Returns the updated list.
  addRecipeToList @8 (req :AddRecipeRequest) -> (list :ShoppingList);

  # === Recipes ===

  # Search the household's recipes. Page is 1-based.
  searchRecipes @9 (req :SearchRequest) -> (resp :SearchResponse);

  # One recipe by slug (Mealie's stable URL key), with detail.
  getRecipe @10 (slug :Text) -> (recipe :Recipe);

  # Import a recipe by scraping a URL — fetched THROUGH the forward
  # proxy (a blocked host or SSRF target surfaces here as an error and a
  # denied net.egress audit row, never a connection). Returns the slug
  # of the created recipe.
  importRecipeUrl @11 (url :Text) -> (slug :Text);

  # === Streaming ===

  # Subscribe to changes on a list's items (for agents that want push
  # rather than poll). Returns a Subscription cap; dropping it cancels.
  # NOTE: not yet implemented — Mealie has no native push surface, so
  # this will poll the list endpoint once wired (same plan as the memos
  # bridge). Reserved here so the interface is stable.
  subscribe @12 (listId :Text, listener :ChangeListener) -> (subscription :ChangeSubscription);

  # === Types ===

  struct ShoppingList {
    # Mealie UUID. Pass back as `id` / `listId`.
    id @0 :Text;
    name @1 :Text;
    # Populated by getList; empty in listLists summaries.
    items @2 :List(Item);
  }

  struct Item {
    id @0 :Text;
    # Free-text body when this isn't a structured food row (the common
    # case). For a food row Mealie may leave this empty and fill `food`.
    note @1 :Text;
    quantity @2 :Float64;
    # Unit name ("lbs", "cups"), empty if none.
    unit @3 :Text;
    # Food name when this is a structured ingredient row, else empty.
    food @4 :Text;
    isFood @5 :Bool;
    checked @6 :Bool;
    # Ordering within the list.
    position @7 :UInt32;
    # Category / aisle label name, empty if unlabeled.
    label @8 :Text;
    # Mealie's pre-rendered one-line string ("2 lbs apples"), handy for
    # list views that don't want to recompose quantity/unit/food/note.
    display @9 :Text;
  }

  struct AddItemRequest {
    listId @0 :Text;
    # Free text ("milk", "2 lbs apples"). Stored as a non-food note.
    note @1 :Text;
    # 0 → Mealie default (1).
    quantity @2 :Float64;
    # Optional category/aisle label id ("" = none).
    labelId @3 :Text;
  }

  struct UpdateItemRequest {
    id @0 :Text;
    note @1 :Text;
    quantity @2 :Float64;
    checked @3 :Bool;
    position @4 :Int32;
    # Category/aisle label id (applied only when mask has "label").
    labelId @5 :Text;
    # Which fields above to actually apply: "note", "quantity",
    # "checked", "position", "label". Empty mask = no-op.
    updateMask @6 :List(Text);
  }

  struct AddRecipeRequest {
    listId @0 :Text;
    # Recipe UUID (Recipe.id), not the slug.
    recipeId @1 :Text;
    # Quantity multiplier; 0 → 1×.
    scale @2 :Float64;
  }

  struct SearchRequest {
    # Empty = all recipes.
    search @0 :Text;
    # 1-based; 0 → 1.
    page @1 :UInt32;
    # 0 → 50, server-capped.
    perPage @2 :UInt32;
  }

  struct SearchResponse {
    recipes @0 :List(Recipe);
    page @1 :UInt32;
    # Total matching across all pages (Mealie returns this), so callers
    # can drive pagination.
    total @2 :UInt32;
  }

  struct Recipe {
    # Mealie UUID. Pass as AddRecipeRequest.recipeId.
    id @0 :Text;
    # Stable URL key. Pass to getRecipe.
    slug @1 :Text;
    name @2 :Text;
    description @3 :Text;
    # ISO-ish free text as Mealie stores it ("45 minutes").
    totalTime @4 :Text;
    recipeYield @5 :Text;
  }
}
