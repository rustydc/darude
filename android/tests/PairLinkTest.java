package io.darude.shelves;

public final class PairLinkTest {
    private static void check(boolean ok, String message) {
        if (!ok) throw new AssertionError(message);
    }

    public static void main(String[] args) {
        String code = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOP_";
        String origin = "https://darude.example:8443";
        String fragment = "#widget=" + code;
        PairLink link = new PairLink(" " + origin + "/" + fragment + "\n");
        check(link.origin.equals(origin) && link.code.equals(code), "pairing link parsing");
        for (String candidate : new String[] {
                "http://darude.example/", "https://user@darude.example/", "https://darude.example:99999/",
                origin + "/path", origin + "/?code=x", origin + "/#another", origin + "/#widget=a",
                "intent://pair/", "file:///tmp/", "//darude.example/"
        }) {
            try {
                new PairLink(candidate + fragment);
                throw new AssertionError("Accepted invalid link " + candidate);
            } catch (IllegalArgumentException expected) {}
        }
        check(PairLink.grain(origin, "https://jot-4.darude.example:8443/"), "custom port");
        check(PairLink.grain("https://darude.example", "https://abc.darude.example/"), "standard port");
        for (String candidate : new String[] {
                "http://g.darude.example:8443/", "https://g.darude.example/", origin + "/",
                "https://other.example:8443/", "https://evildarude.example:8443/",
                "https://g.darude.example.evil:8443/", "https://x.y.darude.example:8443/",
                "https://user@g.darude.example:8443/", "https://g.darude.example:8443/?token=x",
                "https://g.darude.example:8443/_handoff", "https://g.darude.example:8443/#link",
                "intent://g.darude.example:8443/", "https://g.darude.example:8443/\\bad"
        }) check(!PairLink.grain(origin, candidate), "Accepted invalid grain " + candidate);
    }
}
