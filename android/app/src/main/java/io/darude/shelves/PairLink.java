package io.darude.shelves;

import java.net.URI;

// Pairing codes only travel in the URL fragment and the exchange header.
// Never follow redirects with a credential or open a server-provided intent.
final class PairLink {
    final String origin, code;

    PairLink(String text) {
        URI uri = URI.create(text.trim());
        String fragment = uri.getRawFragment();
        if (!valid(uri) || fragment == null || !fragment.matches("widget=[A-Za-z0-9_-]{43}"))
            throw new IllegalArgumentException("Invalid pairing link");
        origin = "https://" + uri.getRawAuthority();
        code = fragment.substring(7);
    }

    private static boolean valid(URI u) {
        return "https".equals(u.getScheme()) && u.getHost() != null && u.getUserInfo() == null
                && u.getRawQuery() == null && "/".equals(u.getRawPath()) && u.getPort() <= 65535;
    }

    static boolean grain(String origin, String url) {
        try {
            URI server = URI.create(origin);
            URI target = URI.create(url);
            if (!valid(target) || target.getFragment() != null || target.getPort() != server.getPort())
                return false;
            String suffix = "." + server.getHost();
            String host = target.getHost();
            return host.endsWith(suffix) && host.indexOf('.') == host.length() - suffix.length();
        } catch (IllegalArgumentException badUrl) {
            return false;
        }
    }
}
