# Stock-wire client probe (S01)

This .NET 10 console links the stock SRS client's actual networking handlers —
`TCPClientHandler`, `UDPVoiceHandler`, `EventBus`, `SyncedServerSettings`,
`ConnectedClientsSingleton` — plus every wire model/serializer they use,
unchanged from the pinned upstream checkout (`d01f540c`, see
[docs/PROTOCOL.md](../../docs/PROTOCOL.md)). It then acts as a real client
against a loopback server under test: SYNC + version/settings checks, EAM
Blue authentication, a radio update, UDP registration, and marker voice
packets in both directions (received packets are decoded with upstream's
`UDPVoicePacket.DecodeVoicePacket`).

Use [scripts/test_stock_client.py](../../scripts/test_stock_client.py), which
starts the Rust `srs-server` and a Rust `srs-client` peer
(`crates/srs-client/examples/stock_interop_peer.rs`) and orchestrates the
exchange. No audio devices are opened; traffic is loopback only.

`Shims.cs` replaces only non-wire infrastructure: NLog logging (to stderr),
the Caliburn.Micro event-aggregator plumbing behind upstream's `EventBus`
(same subscribe/publish/marshal semantics, no UI thread), the idle-timeout
settings read (upstream default 600 s), and `UpdaterChecker` (entry-assembly
version pinned to the 2.4.1.0 compatibility declaration, plus upstream's
`1.9.0.0` minimum). Packet layout, JSON shapes, numeric enums and handler
behaviour are upstream code compiled unchanged.

Boundary: this proves the upstream Common networking layer interoperates with
`srs-server`. It does not run the stock WPF application, its audio devices,
or its DCS Lua integration.
