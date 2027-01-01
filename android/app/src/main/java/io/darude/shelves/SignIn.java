package io.darude.shelves;

import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.security.SecureRandom;
import java.util.Base64;
import java.util.Locale;

// Bind each browser round trip to this app, server and sign-in attempt.
// Neither the server nor the verifier is taken from the callback intent.
final class SignIn {
    private static final SecureRandom RANDOM = new SecureRandom();
    private static final Base64.Encoder ENCODE = Base64.getUrlEncoder().withoutPadding();
    final String origin, verifier, state;

    SignIn(String address) {
        String text = address.trim();
        if (!text.contains("://")) text = "https://" + text;
        URI uri = URI.create(text);
        if (!validServer(uri) || !("".equals(uri.getRawPath()) || "/".equals(uri.getRawPath())))
            throw new IllegalArgumentException("Enter a Darude server address");
        origin = "https://" + uri.getRawAuthority().toLowerCase(Locale.ROOT);
        verifier = random();
        state = random();
    }

    private static String random() {
        byte[] bytes = new byte[32];
        RANDOM.nextBytes(bytes);
        return ENCODE.encodeToString(bytes);
    }

    static String challenge(String verifier) {
        try {
            return ENCODE.encodeToString(MessageDigest.getInstance("SHA-256")
                    .digest(verifier.getBytes(StandardCharsets.US_ASCII)));
        } catch (NoSuchAlgorithmException impossible) {
            throw new AssertionError(impossible);
        }
    }

    String url() {
        return origin + "/android?challenge=" + challenge(verifier) + "&state=" + state;
    }

    static boolean accepts(String callback, String expected) {
        return callback != null && expected != null && expected.matches("[a-zA-Z0-9_-]{43}")
                && callback.matches("darudeshelves://login\\?code=[a-zA-Z0-9_-]{43}&state=" + expected);
    }

    private static boolean validServer(URI u) {
        return "https".equalsIgnoreCase(u.getScheme()) && u.getHost() != null && u.getUserInfo() == null
                && u.getRawQuery() == null && u.getRawFragment() == null && u.getPort() != 0
                && u.getPort() <= 65535 && !u.getRawAuthority().endsWith(":");
    }

    static boolean callId(String id) {
        return id != null && id.matches("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}");
    }

    static boolean call(String origin, String url) {
        int fragment = url.indexOf("#call/");
        return fragment > 0 && grain(origin, url.substring(0, fragment))
                && callId(url.substring(fragment + 6));
    }

    static boolean grain(String origin, String url) {
        try {
            URI server = URI.create(origin);
            URI target = URI.create(url);
            if (!validServer(target) || !"/".equals(target.getRawPath())
                    || target.getPort() != server.getPort()) return false;
            String suffix = "." + server.getHost();
            String host = target.getHost().toLowerCase(Locale.ROOT);
            return host.endsWith(suffix) && host.indexOf('.') == host.length() - suffix.length();
        } catch (IllegalArgumentException badUrl) {
            return false;
        }
    }
}
