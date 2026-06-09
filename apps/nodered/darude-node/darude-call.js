// "darude call" — invoke a capability the user has powerboxed into this
// grain, straight from a flow. No API key, no URL, no stored secret: the
// cap arrives over accept_cap.v1 and the nodered-bridge dispatches it
// generically. This node just speaks the bridge's tool socket
// (DARUDE_NODERED_TOOL_SOCK): one JSON request line, one JSON reply line.
//
//   describe : {"op":"describe"}            -> {"tools":[{handle,iface,methods:[{name,params}]}]}
//   call     : {"handle","method","args"}   -> {"result":…} | {"error":…}

const net = require("net");

// Send one newline-JSON request to the bridge's tool socket and resolve
// with the parsed reply line.
function toolSocketRequest(payload) {
  return new Promise((resolve, reject) => {
    const sockPath = process.env.DARUDE_NODERED_TOOL_SOCK;
    if (!sockPath) {
      return reject(new Error("DARUDE_NODERED_TOOL_SOCK not set (no tool inlet)"));
    }
    const client = net.createConnection(sockPath);
    let buf = "";
    let settled = false;
    const finish = (fn, arg) => {
      if (settled) return;
      settled = true;
      try { client.end(); } catch (e) { /* ignore */ }
      fn(arg);
    };
    client.on("connect", () => client.write(JSON.stringify(payload) + "\n"));
    client.on("data", (d) => {
      buf += d.toString();
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      let reply;
      try {
        reply = JSON.parse(buf.slice(0, nl));
      } catch (e) {
        return finish(reject, new Error("bad reply from tool socket: " + e.message));
      }
      finish(resolve, reply);
    });
    client.on("error", (e) => finish(reject, e));
  });
}

module.exports = function (RED) {
  function DarudeCallNode(config) {
    RED.nodes.createNode(this, config);
    const node = this;
    node.cap = config.cap;
    node.method = config.method;

    node.on("input", function (msg, send, done) {
      send = send || node.send.bind(node);
      done = done || function (err) { if (err) node.error(err, msg); };

      // Config wins; msg overrides per-message. Args come from msg.payload
      // (a plain object of the method's params) unless msg.args is set.
      const handle = node.cap || msg.cap;
      const method = node.method || msg.method;
      const args = (msg.args != null) ? msg.args
        : (msg.payload != null && typeof msg.payload === "object") ? msg.payload
        : {};

      if (!handle || !method) {
        node.status({ fill: "red", shape: "ring", text: "cap/method unset" });
        return done(new Error("darude call: cap and method are required"));
      }

      node.status({ fill: "blue", shape: "dot", text: handle + "." + method });
      toolSocketRequest({ handle: handle, method: method, args: args })
        .then((reply) => {
          if (reply.error) {
            node.status({ fill: "red", shape: "ring", text: "error" });
            return done(new Error(reply.error));
          }
          msg.payload = reply.result;
          node.status({ fill: "green", shape: "dot", text: "ok" });
          send(msg);
          done();
        })
        .catch((err) => {
          node.status({ fill: "red", shape: "ring", text: "error" });
          done(err);
        });
    });

    node.on("close", function () {
      node.status({});
    });
  }
  RED.nodes.registerType("darude call", DarudeCallNode);

  // Editor support: list the caps currently offered into this grain so the
  // config panel can populate its dropdowns. Read-only — gated on
  // flows.read like the rest of the Admin API.
  RED.httpAdmin.get(
    "/darude/caps",
    RED.auth.needsPermission("flows.read"),
    function (req, res) {
      toolSocketRequest({ op: "describe" })
        .then((reply) => res.json(reply.tools || []))
        .catch(() => res.json([]));
    }
  );
};
