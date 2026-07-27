// Copyright 2026 Darude contributors. Licensed under Apache 2.0.
package com.darude.wave;

import com.google.inject.Singleton;

import javax.servlet.Filter;
import javax.servlet.FilterChain;
import javax.servlet.FilterConfig;
import javax.servlet.ServletException;
import javax.servlet.ServletRequest;
import javax.servlet.ServletResponse;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import java.io.IOException;
import java.io.UnsupportedEncodingException;
import java.net.URLDecoder;

/**
 * Platform-served avatars for Wave's participant images.
 *
 * Wave's initials profile fetcher points every avatar {@code <img>} at
 * {@code /iniavatars/<WxH>/<address>}, served by an AWT-rendering servlet
 * inside the 2018-era JVM. Instead of rendering initials in-grain, redirect
 * to the darude platform's avatar endpoint — the same one the forgejo /
 * memos / grist bridges use — which serves the user's uploaded avatar, else
 * generated initials, at {@code /_darude/avatar/by-handle/<handle>.webp}.
 * platformd's reverse proxy intercepts that reserved path on the grain host,
 * so the grain never handles the bytes and the JVM needs no font stack.
 *
 * Address -> handle: every local Wave account is auto-provisioned by
 * {@link DarudeAuthFilter} with local-part = sanitise(X-Darude-Username),
 * so a participant address's local part IS the platform handle for anyone
 * who has ever reached this grain. One lossy corner: platform handles allow
 * '-', which Wave's local-part charset doesn't, so sanitise() maps it to
 * '_' — for such users the by-handle lookup misses and the platform serves
 * its neutral fallback avatar (a stable "?" tile) rather than breaking the
 * image. Remote-domain participants (federation) miss the same way, by
 * design: they have no platform account to leak initials from.
 *
 * Registered on /iniavatars/* ahead of Wave's servlet (see
 * DarudeServerMain), so the AWT path is never exercised.
 */
// @Singleton for guice-servlet's "Filters must be bound as singletons"
// check, same as DarudeAuthFilter.
@Singleton
public final class DarudeAvatarFilter implements Filter {

  private static final String AVATAR_BASE = "/_darude/avatar/by-handle/";

  @Override public void init(FilterConfig cfg) { }
  @Override public void destroy() { }

  @Override
  public void doFilter(ServletRequest sreq, ServletResponse sresp, FilterChain chain)
      throws IOException, ServletException {
    if (!(sreq instanceof HttpServletRequest) || !(sresp instanceof HttpServletResponse)) {
      chain.doFilter(sreq, sresp);
      return;
    }
    HttpServletRequest req = (HttpServletRequest) sreq;
    HttpServletResponse resp = (HttpServletResponse) sresp;

    // /iniavatars/100x100/rusty@local.net -> "rusty@local.net". The URI is
    // undecoded; addresses may arrive with %40 for '@'.
    String uri = req.getRequestURI();
    String address = uri.substring(uri.lastIndexOf('/') + 1);
    try {
      address = URLDecoder.decode(address, "UTF-8");
    } catch (UnsupportedEncodingException | IllegalArgumentException e) {
      // UTF-8 always exists; a malformed %-escape just stays undecoded and
      // falls through to the handle sanitisation below.
    }
    int at = address.indexOf('@');
    String local = at >= 0 ? address.substring(0, at) : address;

    // Platform handles are exactly [a-z0-9_-] — never '.', which also makes
    // ".webp" parse unambiguously on the platform side (it splits the
    // extension at the first '.'). A local part with any character outside
    // that set can't be an auto-provisioned account, so don't strip-and-risk
    // aliasing onto a different real user (e.g. john.doe@remote.org must NOT
    // become john's avatar) — collapse to "_", which the platform renders as
    // its neutral fallback tile. This also keeps the emitted Location safe
    // whatever the request path contained.
    String handle = local.toLowerCase();
    for (int i = 0; i < handle.length(); i++) {
      char c = handle.charAt(i);
      if (!((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-')) {
        handle = "_";
        break;
      }
    }
    if (handle.isEmpty()) {
      handle = "_";
    }

    // Short-lived cache on the redirect itself; the platform sets its own
    // cache headers on the image it serves.
    resp.setHeader("Cache-Control", "private, max-age=300");
    resp.sendRedirect(AVATAR_BASE + handle + ".webp");
  }
}
