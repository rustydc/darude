"""Exercise an actual packaged Relay and platformd on a one-port UDP pool."""
import os
from pathlib import Path
import secrets
import socket
import struct
import tempfile
import time
from urllib.error import HTTPError

import delegation


def check(request, launched, directory):
    package = next(p for p in request("/api/apps") if p["app_id"] == "relay")
    assert package["requires"]["net"]["udp"] == ["media"]

    def launch():
        instance = request(f"/api/apps/{package['id']}/launch", {"name": "Media"})["instanceId"]
        launched.append(instance)
        return instance

    def await_status(status):
        for _ in range(160):
            if any(i["id"] == grain and i["status"] == status for i in request("/api/instances")):
                return
            time.sleep(.2)
        raise AssertionError(f"Relay did not reach {status}")

    def join():
        endpoint = f"/app/{grain}/api"
        me = request(endpoint, dict(op="join"))["me"]
        return request(endpoint, dict(op="call", action="join", room=1, me=me))

    port = int(os.environ["DARUDE_UDP_PORTS"].split("-")[0])
    address = ("127.0.0.1", port)

    def binding():
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
            client.settimeout(3)
            client.bind(("127.0.0.1", 0))
            packet = bytes.fromhex("000100002112a442") + os.urandom(12)
            client.sendto(packet, address)
            answer, source = client.recvfrom(256)
            assert source == address and answer[4:20] == packet[4:]
            assert answer[:4] == bytes.fromhex("0101000c")
            external, ip = struct.unpack("!HI", answer[26:])
            assert external ^ 0x2112 == client.getsockname()[1]
            assert ip ^ 0x2112a442 == 0x7f000001

    def free():
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as listener:
            for _ in range(100):
                try:
                    listener.bind(address)
                    return
                except OSError:
                    time.sleep(.05)
            raise AssertionError("UDP port not released")

    grain = launch()
    await_status("ready")
    assert join()["media"]
    binding()
    request(f"/api/instances/{grain}/stop", {})
    await_status("stopped")
    free()
    request(f"/api/instances/{grain}/wake", {})
    await_status("ready")
    binding()
    try:
        request("/api/admin/udp", dict(instanceId=grain, slot="undeclared", grant=True))
        raise AssertionError("undeclared grant")
    except HTTPError as e:
        assert e.code == 400
    change = dict(instanceId=grain, slot="media")
    assert request("/api/admin/udp", dict(**change, grant=False))["port"] is None
    free()
    assert not join()["media"]
    request(f"/api/instances/{grain}/stop", {})
    await_status("stopped")
    request(f"/api/instances/{grain}/wake", {})
    await_status("ready")
    assert not join()["media"]
    assert request("/api/admin/udp", dict(**change, grant=True))["port"] == port
    request(f"/api/instances/{grain}/stop", {})
    await_status("stopped")
    request(f"/api/instances/{grain}/wake", {})
    await_status("ready")
    binding()
    request(f"/api/instances/{grain}/stop", {})
    await_status("stopped")
    request(f"/api/instances/{grain}", method="DELETE")
    launched.remove(grain)
    free()
    grain = launch()
    await_status("ready")
    binding()
    print("UDP assignment, STUN, wake, deny, grant, deletion and port reuse passed")
    if os.environ.get("RELAY_TEST_BROWSER"):
        from calls import browser_calls, sync_playwright

        if ice := os.environ.get("RELAY_TEST_ICE_SERVERS"):
            request(f"/api/instances/{grain}/stop", {})
            await_status("stopped")
            (directory / "instances" / grain / "state" / "ice-servers.json").write_text(ice)
            request(f"/api/instances/{grain}/wake", {})
            await_status("ready")
        accounts = []
        for name in ("alice", "bob", "carol"):
            login = dict(handle=name, password=secrets.token_urlsafe(24))
            request("/api/users", dict(displayName=name.title(), **login))
            request(f"/api/instances/{grain}/share", dict(handle=name, permissions=["edit"]))
            accounts.append(login)
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=os.environ.get("CHROMIUM", "/usr/bin/chromium"),
                                        args=["--no-sandbox", "--use-fake-ui-for-media-stream",
                                              "--use-fake-device-for-media-stream"])
            browser_calls(browser, delegation.PORT, grain=grain, accounts=iter(accounts))
            browser.close()
        print("Packaged Relay media and administrator permission checks passed")


if __name__ == "__main__":
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    os.environ.update(DARUDE_UDP_ADDRESS="127.0.0.1", DARUDE_UDP_BIND="127.0.0.1",
                      DARUDE_UDP_AUTO_GRANT="relay:media", DARUDE_UDP_PORTS=f"{port}-{port}")
    os.environ["RUST_LOG"] = "info"
    with tempfile.TemporaryDirectory(prefix="du-") as directory:
        root = Path(directory)
        delegation.run(root, lambda request, launched: check(request, launched, root))
