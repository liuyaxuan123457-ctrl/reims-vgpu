# Enumerate an iPad Air M3 over USB on Windows

This experimental source helper exposes one iPad Air M3 to a running x86-64
macOS Reims guest on Windows. It checks for USB ID `05ac:12ab`, device
revision `1503`, and the initial four-configuration layout. The session
ends when the device changes its USB address. The first enumeration is the
test target. Reattaching after Apple's mode change and Xcode are pending.

## Prepare the guest and host

- Start the guest with a Windows QEMU build that lists `usb-redir` in
  `-device help`. The guest must have the standard `xhci` controller.
- Use 64-bit PowerShell 7, 64-bit Python 3.10 or later with PyUSB 1.3.1, and
  Go to build the local QMP relay.
- Download and extract the signed [libusb-win32 1.4.0.2 binary
  release](https://github.com/mcuee/libusb-win32/releases/tag/release_1.4.0.2).
  The `bin/amd64` directory contains the matching SYS and DLL files.
  The helper checks their hashes before use.
- Connect just one unlocked iPad in normal mode. Windows must already
  recognize it, and the device must be unshared by usbipd-win.

From the repository root, in an ordinary PowerShell window:

```powershell
py -3 -m venv .\build\windows-ipad-air-m3\venv
.\build\windows-ipad-air-m3\venv\Scripts\python.exe -m pip install PyUSB==1.3.1
go build -o .\build\windows-ipad-air-m3\qmp-relay.exe .\scripts\windows-ipad-air-m3\qmp-relay.go
.\build\windows-ipad-air-m3\venv\Scripts\python.exe .\scripts\windows-ipad-air-m3\attach.py `
  --vm-dir 'C:\path\to\vm' `
  --relay .\build\windows-ipad-air-m3\qmp-relay.exe `
  --driver-dir 'C:\path\to\libusb-win32\bin\amd64'
```

The VM directory is the one shown by `reims-ctl list`. Use `--qmp` if
the running guest's QMP socket lives outside that directory.

Approve Windows elevation for the temporary filter. When prompted, unplug
the iPad, wait two seconds and plug it back into the same port. The
terminal reports when the guest reads the USB device descriptor. When it
requests a final unplug, leave the iPad disconnected until it confirms
Windows restoration. If an interrupted session reports pending recovery,
unplug the iPad and run
`pwsh -File .\scripts\windows-ipad-air-m3\driver-session.ps1 -Recover`
from an elevated PowerShell 7 window before reconnecting.

The driver transaction, USB access and forwarding protocol are adapted from
[MonchiLin's Windows iPad contribution](https://github.com/MonchiLin/reims-vgpu/tree/5e69f1ba9d0f0267a670a1fb836b794184ec36bf/scripts/windows-ipad)
under this repository's [dual license](../LICENSE).
