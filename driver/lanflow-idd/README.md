# LanFlow Virtual Display Driver

This directory contains the LanFlow-specific adaptation of Microsoft's
IddCx indirect display sample. It exposes one temporary 1920x1080/60 virtual
monitor and supports 2560x1440 and 1280x720 modes.

The Rust host creates the software device with `SwDeviceCreate` during startup
and closes it with `SwDeviceClose` during graceful shutdown. The companion
driver is not installed automatically by the Rust host; install it once with
the helper script so that each LanFlow process can create and remove only its
temporary software device.

## Build

From the repository root, run `powershell -ExecutionPolicy Bypass -File
driver\\build.ps1`. This builds `Release | x64` with the matching Windows
SDK/WDK and creates `driver\\virtual-display-package` containing:

- `IddSampleDriver.dll`
- `LanFlowVirtualDisplay.inf`
- the generated catalog/signature files

Run `powershell -ExecutionPolicy Bypass -File
driver\\install-virtual-display.ps1` from an elevated PowerShell to install the
package once. The script changes Windows driver state and is intentionally not
run by LanFlow.

The current machine needs the Visual Studio Windows Driver Kit component for
the `WindowsUserModeDriver10.0` platform toolset. The standalone WDK headers
and libraries are installed, but the Visual Studio integration is a separate
component.

## Runtime contract

The software-device identifiers are:

- Enumerator: `LanFlowVirtualDisplay`
- Parent: `HTREE\\ROOT\\0`
- Hardware/compatible ID: `LanFlowVirtualDisplay`

The display is temporary. Closing the software-device handle removes it from
Windows; no permanent display configuration is intended.
