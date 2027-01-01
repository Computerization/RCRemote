# Virtual Display Driver for x64 Windows

The machine installer ships the unmodified INF, catalog and UMDF DLL from
[VirtualDrivers 26.12.3](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/26.12.3),
asset `VirtualDisplayDriver-x64.Driver.Only.zip`. Its SHA-256 is
`9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066`.
The [MIT license](LICENSE.txt) is installed with the desktop app.

The Windows service creates a software device only after the administrator
enables this feature in Settings. Windows stages the signed driver using SetupAPI.
No publisher certificates, test-signing configuration, EDID overrides, global
driver settings or third-party installers are required by the app. Windows may
require a separate publisher prompt or reject installation under local policy.
The default mode list comes from the driver. RCRemote does not change the
physical monitor to emulate unsupported modes.
