"""Start a pinned, empty JetStream fixture for loopback-only owner tests."""

from contextlib import contextmanager
import socket
import subprocess
from time import monotonic, sleep

from fixture_mongo import output


@contextmanager
def fixture_jetstream(config=None):
    with restartable_jetstream(config) as (port, _):
        yield port


@contextmanager
def restartable_jetstream(config=None):
    image = output("docker", "compose", "--env-file", "tests/integration/compose.env",
                   "-f", "compose.yaml", "-f", "compose.delivery.yaml", "config", "--images", "nats")
    command = ["docker", "run", "-d", "-p", "127.0.0.1::4222"]
    if config is not None:
        command.extend(("--mount", f"type=bind,source={config},target=/etc/nats/fixture.conf,readonly"))
    command.extend((image, "-js"))
    if config is not None:
        command.extend(("-c", "/etc/nats/fixture.conf"))
    nats = output(*command)
    try:
        def ready_port():
            host, port = output("docker", "port", nats, "4222/tcp").split(":")
            if host != "127.0.0.1" or not port.isdigit():
                raise RuntimeError("Test broker must be bound to loopback")
            wait_for_nats(port)
            return port

        def restart():
            subprocess.run(["docker", "restart", "--time", "5", nats],
                           stdout=subprocess.DEVNULL, check=True, timeout=30)
            return ready_port()

        yield ready_port(), restart
    finally:
        subprocess.run(["docker", "rm", "-fv", nats], stdout=subprocess.DEVNULL,
                       check=True, timeout=30)


def wait_for_nats(port):
    deadline = monotonic() + 15
    while monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", int(port)), timeout=1) as connection:
                with connection.makefile("rb") as response:
                    if response.readline(4096).startswith(b"INFO "):
                        return
        except OSError:
            pass
        sleep(0.1)
    raise RuntimeError("Loopback NATS fixture did not become ready")
