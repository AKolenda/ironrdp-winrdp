# IronRDP RDP-UDP

Reliable UDP transport implemented as described in [MS-RDPEUDP] and
[MS-RDPEUDP2].

[MS-RDPEUDP] defines the handshake and the version 1 and 2 data path.
Version 3 switches to [MS-RDPEUDP2] for data transfer.
The two documents use opposite byte orders and number the bits in their diagrams in opposite directions.
Call `RdpeudpConnection::negotiated_version` after the handshake to see which version the peers selected.

Sans-I/O: the state machine is driven by datagrams and by a caller-supplied
instant, and returns the datagrams it wants sent. It performs no I/O and reads
no clock, so it can be driven by any runtime.

This crate is part of the [IronRDP] project.

[IronRDP]: https://github.com/Devolutions/IronRDP
[MS-RDPEUDP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp/
[MS-RDPEUDP2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp2/
