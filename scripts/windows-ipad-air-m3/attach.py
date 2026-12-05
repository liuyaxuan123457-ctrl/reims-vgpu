"""Enumerate an iPad Air M3 in a running Windows Reims guest."""
import argparse
from contextlib import closing, contextmanager
import json
from pathlib import Path
from queue import Empty, Queue
from secrets import token_hex
import socket
import struct
import subprocess
import sys
from threading import Event, Thread
from time import monotonic, sleep

from driver_pipe import driver_session, peer_is_qemu
from usb_device import IPAD, REVISION, Ipad, backend_from
from usb_hub import Hub
import usb_redir


class Monitor:
    def __init__(self, process):
        self.process = process
        if "QMP" not in self.read():
            raise RuntimeError("QEMU did not send a QMP greeting")
        self.call("qmp_capabilities")

    def read(self):
        line = self.process.stdout.readline()
        if not line:
            raise RuntimeError("QEMU closed the monitor connection")
        return json.loads(line)

    def call(self, command, **arguments):
        packet = {"execute": command}
        if arguments:
            packet["arguments"] = arguments
        self.process.stdin.write(json.dumps(packet).encode() + b"\n")
        self.process.stdin.flush()
        while True:
            answer = self.read()
            if "event" in answer:
                continue
            if "error" in answer:
                raise RuntimeError(f"{command}: {answer['error']['desc']}")
            return answer["return"]


class Guest:
    def __init__(self, directory, qmp_path, relay):
        self.pid_file = directory / "qemu.pid"
        self.pid = self.current_pid()
        if self.pid is None:
            raise ValueError("The VM has no valid QEMU PID")
        self.qmp_path = qmp_path
        self.relay = relay

    def current_pid(self):
        try:
            pid = int(self.pid_file.read_text().strip())
            return pid if pid > 0 else None
        except (FileNotFoundError, ValueError):
            return None

    @contextmanager
    def monitor(self):
        if self.current_pid() != self.pid:
            raise RuntimeError("The VM stopped or restarted during the session")
        with subprocess.Popen([str(self.relay), str(self.qmp_path)], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, creationflags=subprocess.CREATE_NO_WINDOW) as process:
            try:
                monitor = Monitor(process)
                if self.current_pid() != self.pid:
                    raise RuntimeError("The VM restarted before the monitor opened")
                yield monitor
            finally:
                process.stdin.close()


class MeasuredIpad(Ipad):
    def __init__(self, backend, info, superspeed):
        super().__init__(backend, info)
        self.speed = 3 if superspeed else self.speed
        self.descriptor_read = False
        self.mode_request_seen = False

    def control(self, setup, data):
        kind, request, value, index, _ = setup
        if (kind, request) == (0xC0, 0x52) and not self.mode_request_seen:
            self.mode_request_seen = True
            print(f"The guest requested Apple USB mode {index}.", flush=True)
        reply = super().control(setup, data)
        if (kind, request, value) == (0x80, 6, 0x0100) and len(reply) >= 18:
            if struct.unpack_from("<HHH", reply, 8) == (*IPAD, REVISION) and not self.descriptor_read:
                self.descriptor_read = True
                print("The guest read the iPad Air M3 USB device descriptor.", flush=True)
        return reply


def air_m3(info):
    return (info is not None and info.ids == IPAD
            and struct.unpack_from("<H", info.descriptor, 12)[0] == REVISION)


def initial_configuration(hub):
    info = hub.connection()
    if not air_m3(info) or (info.config, info.count) != (1, 4):
        raise ValueError("Expected one iPad Air M3 in its initial USB configuration")
    values = {hub.configuration(index)[5] for index in range(info.count)}
    if len(values) != info.count or info.config not in values:
        raise ValueError("The iPad USB configuration descriptors are inconsistent")
    return info


def superspeed_for_session(hub):
    raw = hub.query(279, struct.pack("<IIII", hub.port, 16, 4, 0), 16)
    if len(raw) != 16:
        raise ValueError("Windows did not report the USB link speed")
    _, _, _, flags = struct.unpack("<IIII", raw)
    return bool(flags & 1)


def still_connected(hub, initial, guest):
    try:
        current = hub.connection()
        return (air_m3(current) and current.address == initial.address
                and guest.current_pid() == guest.pid)
    except (OSError, ValueError):
        return False


def export_device(listener, guest, device, done, present):
    listener.settimeout(0.25)
    deadline = monotonic() + 25
    while not done.is_set() and present():
        if monotonic() >= deadline:
            raise TimeoutError("QEMU did not connect to the iPad forwarder")
        try:
            peer, _ = listener.accept()
        except TimeoutError:
            continue
        with peer:
            if not peer_is_qemu(peer, guest.pid):
                continue
            peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            peer.settimeout(0.5)
            next_check = 0.0

            def stopped():
                nonlocal next_check
                if done.is_set():
                    return True
                now = monotonic()
                if now >= next_check:
                    next_check = now + 0.25
                    return not present()
                return False

            usb_redir.serve(peer, device, stopped)
            return


def remove_guest_device(guest, device_id, chardev):
    if guest.current_pid() != guest.pid:
        return
    with guest.monitor() as qmp:
        def device_exists():
            return any(item["name"] == device_id for item in qmp.call("qom-list", path="/machine/peripheral"))

        if device_exists():
            qmp.call("device_del", id=device_id)
            deadline = monotonic() + 5
            while device_exists():
                if monotonic() >= deadline:
                    raise RuntimeError("QEMU did not remove the iPad device")
                sleep(0.1)
        if any(item["label"] == chardev for item in qmp.call("query-chardev")):
            qmp.call("chardev-remove", id=chardev)


def bridge(guest, device, present):
    suffix = token_hex(6)
    device_id, chardev = f"ipad-{suffix}", f"ipad-char-{suffix}"
    done, errors = Event(), Queue()
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]

        def worker():
            try:
                export_device(listener, guest, device, done, present)
            except (OSError, RuntimeError, ValueError) as exc:
                errors.put(exc)

        exporter = Thread(target=worker)
        exporter.start()
        try:
            with guest.monitor() as qmp:
                qmp.call("chardev-add", id=chardev, backend={"type": "socket", "data": {
                    "server": False, "addr": {"type": "inet", "data": {"host": "127.0.0.1", "port": str(port)}},
                }})
                qmp.call("device_add", driver="usb-redir", id=device_id, chardev=chardev, bus="xhci.0")
                deadline = monotonic() + 12
                while monotonic() < deadline and exporter.is_alive():
                    if qmp.call("qom-get", path=f"/machine/peripheral/{device_id}", property="attached") is True:
                        print("iPad attached to the guest USB bus.", flush=True)
                        break
                    sleep(0.15)
                else:
                    try:
                        raise errors.get_nowait()
                    except Empty:
                        # A guest descriptor read can already have triggered USB re-enumeration.
                        if not device.descriptor_read:
                            raise TimeoutError("The iPad did not attach to the guest USB bus") from None

            deadline = monotonic() + 65
            while monotonic() < deadline and exporter.is_alive():
                sleep(0.25)
            return device.descriptor_read
        finally:
            try:
                remove_guest_device(guest, device_id, chardev)
            finally:
                done.set()
                exporter.join()


def run(guest, directory):
    with guest.monitor() as qmp:
        models = qmp.call("device-list-properties", typename="usb-redir")
        if not any(item["name"] == "chardev" for item in models):
            raise RuntimeError("The guest QEMU does not support usb-redir")
        qmp.call("qom-list", path="/machine/peripheral/xhci")
    backend = backend_from(directory)
    with driver_session(directory) as driver:
        selected = driver.expect("selected")
        with closing(Hub(selected["hub_instance"], int(selected["hub_port"]))) as hub:
            initial_configuration(hub)
            driver.stream.write(b"B")
            driver.expect("replug")
            print("Unplug the iPad, wait two seconds, then plug it into the same USB port.", flush=True)
            driver.expect("probe", timeout=105)
            capture = initial_configuration(hub)
            driver.stream.write(b"P")
            driver.expect("switch")
            with closing(MeasuredIpad(backend, capture, superspeed_for_session(hub))) as device:
                proof = bridge(guest, device, lambda: still_connected(hub, capture, guest))
    print("Windows iPad driver restored.", flush=True)
    return proof


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vm-dir", required=True, type=Path, help="Directory containing qemu.pid")
    parser.add_argument("--qmp", type=Path, help="QMP socket path, if outside the VM directory")
    parser.add_argument("--relay", type=Path, default=Path(__file__).with_name("qmp-relay.exe"))
    parser.add_argument("--driver-dir", required=True, type=Path, help="Verified libusb-win32 bin/amd64 directory")
    args = parser.parse_args(argv)
    try:
        directory = args.vm_dir.resolve(strict=True)
        # Windows AF_UNIX sockets are reparse points that pathlib cannot resolve.
        qmp_path = (args.qmp if args.qmp else directory / "qmp.sock").absolute()
        guest = Guest(directory, qmp_path, args.relay.resolve(strict=True))
        proof = run(guest, args.driver_dir.resolve(strict=True))
    except (OSError, ValueError, RuntimeError) as exc:
        sys.exit(f"iPad USB session: {exc}")
    if not proof:
        sys.exit("The guest did not read the iPad device descriptor before the session ended.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
