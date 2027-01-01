package io.darude.shelves;

public final class SignInTest {
    private static void check(boolean ok, String message) {
        if (!ok) throw new AssertionError(message);
    }

    public static void main(String[] args) {
        String origin = "https://darude.example:8443";
        SignIn login = new SignIn(" darude.example:8443/ ");
        check(origin.equals(login.origin), "server normalization");
        check(login.url().startsWith(origin + "/android?challenge="), "browser address");
        check(!login.url().contains(login.verifier), "verifier must stay private");
        check(!login.verifier.equals(new SignIn(origin).verifier), "unique verifier");
        check(!login.state.equals(new SignIn(origin).state), "unique attempt");
        check(SignIn.challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
                .equals("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"), "RFC 7636 S256");
        String callback = "darudeshelves://login?code=" + new SignIn(origin).state + "&state=" + login.state;
        check(SignIn.accepts(callback, login.state), "login callback");
        check(!SignIn.accepts(callback, new SignIn(origin).state), "wrong attempt");
        check(!SignIn.accepts(callback, null), "unsolicited callback");
        check(!SignIn.accepts(callback.replace("login", "other"), login.state), "unknown route");
        check(!SignIn.accepts(callback + "&origin=https://other.example", login.state), "extra server");
        check(!SignIn.accepts(callback.replace("code=", "code=short&"), login.state), "invalid code");
        for (String candidate : new String[] {
                "http://darude.example/", "https://user@darude.example/", "https://darude.example:99999/",
                origin + "/path", origin + "/?code=x", origin + "/#foo", "", "localhost:0",
                "intent://login/", "file:///tmp/", "//darude.example/"
        }) {
            try {
                new SignIn(candidate);
                throw new AssertionError("Accepted invalid server " + candidate);
            } catch (IllegalArgumentException expected) {}
        }
        String id = "5337e3db-fa5d-47a8-a906-ff32514be670";
        String target = "https://chat.darude.example:8443/#call/" + id;
        check(SignIn.call(origin, target), "call URL");
        check(!SignIn.grain(origin, target), "ordinary shelf URL cannot invoke a call");
        for (String invalid : new String[] {
                target.replace("chat.darude.example", "chat.attacker.example"),
                target.replace("https:", "http:"), target.replace("/#", "/other#"),
                target.replace("#call", "?token=1#call"), target + "#extra",
                target.replace(id, "../other"), target + "/other", target.replace("#call", "#room"),
                target.replace("#call", "#foo#call"), target.replace(":8443", "")
        }) check(!SignIn.call(origin, invalid), "invalid call URL " + invalid);
        check(SignIn.grain(origin, "https://jot-4.darude.example:8443/"), "custom port");
        check(SignIn.grain("https://darude.example", "https://abc.darude.example/"), "standard port");
        for (String candidate : new String[] {
                "http://g.darude.example:8443/", "https://g.darude.example/", origin + "/",
                "https://other.example:8443/", "https://evildarude.example:8443/",
                "https://g.darude.example.evil:8443/", "https://x.y.darude.example:8443/",
                "https://user@g.darude.example:8443/", "https://g.darude.example:8443/?token=x",
                "https://g.darude.example:8443/_handoff", "https://g.darude.example:8443/#link",
                "intent://g.darude.example:8443/", "https://g.darude.example:8443/\\bad"
        }) check(!SignIn.grain(origin, candidate), "Accepted invalid grain " + candidate);
    }
}
