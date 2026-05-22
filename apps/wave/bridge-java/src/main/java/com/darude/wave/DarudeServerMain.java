// Copyright 2026 Darude contributors. Licensed under Apache 2.0.
package com.darude.wave;

import com.google.inject.AbstractModule;
import com.google.inject.Key;
import com.google.inject.Module;
import com.google.inject.Singleton;
import com.google.inject.TypeLiteral;
import com.google.inject.matcher.AbstractMatcher;
import com.google.inject.name.Names;
import com.google.inject.spi.InjectionListener;
import com.google.inject.spi.TypeEncounter;
import com.google.inject.spi.TypeListener;
import com.typesafe.config.Config;
import com.typesafe.config.ConfigFactory;

import org.waveprotocol.box.server.CoreSettingsNames;
import org.waveprotocol.box.server.ServerMain;
import org.waveprotocol.box.server.rpc.ServerRpcProvider;

import java.io.File;

/**
 * Darude-flavoured entry point for Apache Wave.
 *
 * Identical to upstream {@link ServerMain#main(String...)} except for
 * one thing: it installs a Guice {@link TypeListener} that fires the
 * instant {@link ServerRpcProvider} is provisioned, and registers
 * {@link DarudeAuthFilter} on it BEFORE {@code ServerMain.run}
 * proceeds to {@code initializeServlets}. Because filter order in
 * Wave's {@code ServletModule} is insertion order, registering first
 * means running first — our auto-login fires ahead of every other
 * filter Wave adds, so by the time {@code SearchServlet} et al see
 * the request the session principal is already set.
 *
 * No Wave source change. Just a different class file on the
 * classpath; {@code start.sh} switches from {@code -jar} (which
 * pins the Main-Class manifest entry to {@code ServerMain}) to
 * {@code -cp wave.jar:wave-darude-bridge.jar com.darude.wave.DarudeServerMain}.
 */
public final class DarudeServerMain {

  private DarudeServerMain() { }

  public static void main(String... args) throws Exception {
    Module coreSettings = new AbstractModule() {
      @Override
      protected void configure() {
        // Mirror ServerMain.main's coreSettings module.
        Config config = ConfigFactory.load().withFallback(
            ConfigFactory.parseFile(new File("application.conf")).withFallback(
                ConfigFactory.parseFile(new File("reference.conf"))));
        bind(Config.class).toInstance(config);
        bind(Key.get(String.class, Names.named(CoreSettingsNames.WAVE_SERVER_DOMAIN)))
            .toInstance(config.getString("core.wave_server_domain"));

        // Explicit Singleton bindings — belt-and-braces. The classes
        // are already @Singleton-annotated, which IS enough for a
        // plain JIT binding in the parent injector. But Wave's
        // servlet pipeline lives in a CHILD injector
        // (createChildInjector(servletModule) in
        // ServerRpcProvider.startWebSocketServer), and Guice 3's
        // child-injector JIT binding for a class-level-only scope
        // doesn't reliably surface as singleton-scoped when
        // FilterDefinition.init() runs Scopes.isSingleton(binding)
        // on it — we hit
        //   "Filters must be bound as singletons. Key[type=...] was
        //    not bound in singleton scope."
        // An explicit bind().in(Singleton.class) in the parent
        // creates an explicit-scope binding the child resolves
        // through, and the singleton check passes.
        bind(DarudeAuthFilter.class).in(Singleton.class);
        bind(DarudeWaveServlet.class).in(Singleton.class);

        // Guice 3 has TypeListener, not Guice 4's ProvisionListener.
        // The TypeListener fires once per matching type; the inner
        // InjectionListener fires after each instance is fully
        // injected — for ServerRpcProvider (a @Singleton) that's
        // exactly once, immediately before ServerMain.run uses it
        // in initializeServlets().
        bindListener(new AbstractMatcher<TypeLiteral<?>>() {
          @Override
          public boolean matches(TypeLiteral<?> type) {
            return ServerRpcProvider.class.isAssignableFrom(type.getRawType());
          }
        }, new TypeListener() {
          @Override
          public <I> void hear(TypeLiteral<I> type, TypeEncounter<I> encounter) {
            encounter.register(new InjectionListener<I>() {
              @Override
              public void afterInjection(I instance) {
                ServerRpcProvider server = (ServerRpcProvider) instance;
                server.addFilter("/*", DarudeAuthFilter.class);
                // Internal mutation endpoint for wave.v1 — see
                // DarudeWaveServlet. Proxy-side blocking of /_darude/*
                // (in platformd-rs/crates/platformd/src/http.rs) keeps
                // external requests out; the servlet additionally
                // refuses non-loopback remote addrs as a second seal.
                server.addServlet("/_darude/wave/*", DarudeWaveServlet.class);
                System.out.println("darude: registered DarudeAuthFilter on /* and DarudeWaveServlet on /_darude/wave/*");
              }
            });
          }
        });
      }
    };
    ServerMain.run(coreSettings);
  }
}
