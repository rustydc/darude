// Copyright 2026 Darude contributors. Licensed under Apache 2.0.
package com.darude.wave;

import org.waveprotocol.box.server.account.HumanAccountDataImpl;
import org.waveprotocol.box.server.authentication.AccountStoreHolder;
import org.waveprotocol.box.server.authentication.PasswordDigest;
import org.waveprotocol.box.server.persistence.AccountStore;
import org.waveprotocol.wave.model.wave.ParticipantId;

import com.google.inject.Singleton;

import javax.servlet.Filter;
import javax.servlet.FilterChain;
import javax.servlet.FilterConfig;
import javax.servlet.ServletException;
import javax.servlet.ServletRequest;
import javax.servlet.ServletResponse;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import javax.servlet.http.HttpSession;
import java.io.IOException;
import java.security.SecureRandom;

/**
 * Auto-login from X-Darude-Username.
 *
 * On every request, if the header is set, the filter looks up (or
 * creates) the matching Wave account and stamps the HttpSession's
 * "user" attribute with the ParticipantId. That is exactly what
 * AuthenticationServlet does after a successful /auth/signin POST,
 * so all downstream Wave servlets (SearchServlet, FetchServlet,
 * Atmosphere/WebSocket) treat the request as authenticated.
 *
 * The header is trusted because Wave is only reachable from the
 * darude reverse proxy, which strips inbound X-Darude-* and injects
 * its own per-shell-session values; and from the wave-bridge sibling
 * process inside the same grain netns. Either way the value
 * originated inside platformd.
 *
 * Account creation matches RegistrationUtil.createAccountIfMissing
 * without going through the welcome-robot (auto-created accounts
 * don't need a welcome wave; the user is already in the platform
 * shell). The password is random and never leaves this filter — the
 * /auth/signin path is disabled by setting administration.disable_loginpage
 * in server.config, so no one ever needs to type it.
 *
 * USER_FIELD mirrors SessionManagerImpl.USER_FIELD = "user". We
 * don't import SessionManager here because that would pull this
 * filter into Wave's Guice graph; staying outside Guice keeps the
 * filter cheap to register from DarudeServerMain.
 */
// @Singleton required: Wave's ServletModule binds filters via
// filter(url).through(cls), and guice-servlet refuses any filter
// that isn't bound in Singleton scope at injection time
// ("Filters must be bound as singletons").
@Singleton
public final class DarudeAuthFilter implements Filter {

  private static final String USER_FIELD = "user";
  private static final SecureRandom RNG = new SecureRandom();

  @Override public void init(FilterConfig cfg) { }
  @Override public void destroy() { }

  @Override
  public void doFilter(ServletRequest sreq, ServletResponse sresp, FilterChain chain)
      throws IOException, ServletException {
    if (sreq instanceof HttpServletRequest && sresp instanceof HttpServletResponse) {
      HttpServletRequest req = (HttpServletRequest) sreq;
      String handle = req.getHeader("X-Darude-Username");
      if (handle != null && !handle.isEmpty()) {
        try {
          ParticipantId id = ensureAccount(handle);
          // Always set/refresh — if the proxied user changes the
          // session principal must follow. (Wave's session cookie
          // doesn't survive between proxied users in practice, but
          // belt-and-braces.)
          HttpSession session = req.getSession(true);
          session.setAttribute(USER_FIELD, id);
        } catch (Throwable t) {
          // Don't 500 — let the request through unauthenticated.
          // Wave's servlets handle that case by redirecting to
          // /auth/signin (which is disabled, so they'll 404, which
          // is fine for the proxy to surface).
          System.err.println("darude-auth: " + t.getMessage());
        }
      }
    }
    chain.doFilter(sreq, sresp);
  }

  /**
   * Look up or create the account for the given header value. The
   * header is sanitised to Wave's accepted character set
   * ([a-z0-9_.]) before being treated as a participant local-part.
   */
  private static ParticipantId ensureAccount(String rawHandle) throws Exception {
    String safe = sanitise(rawHandle);
    String domain = AccountStoreHolder.getDefaultDomain();
    ParticipantId id = ParticipantId.of(safe + "@" + domain);
    AccountStore store = AccountStoreHolder.getAccountStore();
    if (store.getAccount(id) == null) {
      // Random password the user will never know. Wave requires a
      // PasswordDigest at account creation; the auto-login path
      // bypasses verification entirely, so the secret material is
      // never consulted.
      char[] pw = new char[32];
      for (int i = 0; i < pw.length; i++) {
        pw[i] = (char) ('a' + RNG.nextInt(26));
      }
      try {
        store.putAccount(new HumanAccountDataImpl(id, new PasswordDigest(pw)));
      } finally {
        java.util.Arrays.fill(pw, '\0');
      }
    }
    return id;
  }

  private static String sanitise(String raw) {
    String s = raw.trim().toLowerCase();
    StringBuilder sb = new StringBuilder(s.length());
    for (int i = 0; i < s.length(); i++) {
      char c = s.charAt(i);
      if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '.') {
        sb.append(c);
      } else {
        sb.append('_');
      }
    }
    if (sb.length() == 0) sb.append("user");
    return sb.toString();
  }
}
