// Stock-wire client probe: drives the upstream SRS client's actual TCP and
// UDP networking handlers (linked unchanged from the pinned checkout, see
// StockClientProbe.csproj) against a loopback SRS server under test.
// Invoked by scripts/test_stock_client.py; no audio devices are opened and
// the only traffic is synthetic marker packets on 127.0.0.1.
//
// Usage: StockClientProbe <loopback-address:port> <guid22> <name> <blue-password> <peer-guid22>
using System.Net;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Caliburn.Micro;
using Ciribob.DCS.SimpleRadio.Standalone.Common.Models;
using Ciribob.DCS.SimpleRadio.Standalone.Common.Models.EventMessages;
using Ciribob.DCS.SimpleRadio.Standalone.Common.Models.Player;
using Ciribob.DCS.SimpleRadio.Standalone.Common.Network.Client;
using Ciribob.DCS.SimpleRadio.Standalone.Common.Network.Singletons;

if (args.Length != 5)
    throw new ArgumentException("Usage: StockClientProbe <loopback-address:port> <guid22> <name> <blue-password> <peer-guid22>");

var endpoint = IPEndPoint.Parse(args[0]);
if (endpoint.Address.GetAddressBytes()[0] != 127)
    throw new ArgumentException("probe requires a loopback address");
var guid = args[1];
if (guid.Length != 22)
    throw new ArgumentException("guid must be 22 characters");
var name = args[2];
var password = args[3];
var peerGuid = args[4];

void Fail(string label)
{
    Console.Error.WriteLine($"FAIL: {label}");
    Console.WriteLine($"FAIL: {label}");
    Environment.Exit(1);
}

void Check(bool condition, string label)
{
    if (!condition)
        Fail(label);
}

async Task WaitUntil(Func<bool> condition, string label, int seconds = 15)
{
    var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(seconds);
    while (DateTime.UtcNow < deadline)
    {
        if (condition())
            return;
        await Task.Delay(50);
    }

    Fail($"timeout waiting for {label}");
}

var recorder = new Recorder();
EventBus.Instance.SubscribeOnBackgroundThread(recorder);

var me = new SRClientBase
{
    ClientGuid = guid,
    Name = name,
    Coalition = 0,
    AllowRecord = false,
    Seat = 0,
    RadioInfo = new PlayerRadioInfoBase { unit = name, unitId = 1234 },
    LatLngPosition = new LatLngPosition { lat = 0, lng = 0, alt = 0 }
};
me.RadioInfo.radios[1] = new RadioBase
{
    freq = 251000000, secFreq = 243000000, modulation = Modulation.AM,
    enc = false, encKey = 0, Model = "arc164", Name = "Command"
};

var tcp = new TCPClientHandler(guid, me);
tcp.TryConnect(endpoint);

await WaitUntil(() => recorder.Connected, "TCP connect + SYNC request");
await WaitUntil(() => SyncedServerSettings.Instance.ServerVersion == "2.4.1.0", "SYNC server version 2.4.1.0");
Check(SyncedServerSettings.Instance.GetSettingAsBool(
        Ciribob.DCS.SimpleRadio.Standalone.Common.Settings.Setting.ServerSettingsKeys.EXTERNAL_AWACS_MODE),
    "SYNC settings did not report EXTERNAL_AWACS_MODE");
Check(recorder.VersionMismatch == null, $"unexpected version mismatch: {recorder.VersionMismatch}");
Console.WriteLine("{\"step\":\"sync\",\"server_version\":\"2.4.1.0\",\"eam\":true}");

await EventBus.Instance.PublishOnBackgroundThreadAsync(
    new EAMConnectRequestMessage { Name = name, Password = password });
await WaitUntil(() => recorder.EamCoalition != null || recorder.EamDisconnected, "EAM authentication reply");
Check(!recorder.EamDisconnected, "EAM authentication was refused (disconnect message)");
Check(recorder.EamCoalition == 2, $"EAM coalition was {recorder.EamCoalition}, expected Blue (2)");
Console.WriteLine("{\"step\":\"eam\",\"coalition\":2}");

// The stock client mirrors the granted coalition into its unit state before
// sending radio updates; the probe does the same explicitly.
me.Coalition = 2;
await EventBus.Instance.PublishOnBackgroundThreadAsync(
    new UnitUpdateMessage { FullUpdate = true, UnitUpdate = me });
Console.WriteLine("{\"step\":\"radio-update\",\"radio\":1,\"freq\":251000000,\"modulation\":\"AM\"}");

var udp = new UDPVoiceHandler(guid, endpoint);
udp.Connect();
await WaitUntil(() => udp.Ready, "UDP identity echo (Ready)", 10);
Console.WriteLine("{\"step\":\"udp-ready\"}");

for (var i = 0; i < 3; i++)
{
    var marker = Encoding.ASCII.GetBytes($"STOCKVOICE{i}");
    var sent = udp.Send(new UDPVoicePacket
    {
        Frequencies = [251000000],
        Modulations = [(byte)Modulation.AM],
        Encryptions = [0],
        AudioPart1Bytes = marker,
        AudioPart1Length = (ushort)marker.Length,
        UnitId = 1234,
        PacketNumber = (ulong)(7001 + i),
        RetransmissionCount = 0
    });
    Check(sent, "UDPVoiceHandler.Send refused a voice packet");
    await Task.Delay(50);
}
Console.WriteLine("{\"step\":\"voice-sent\",\"packets\":3}");

var received = 0;
var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(20);
while (received < 3 && DateTime.UtcNow < deadline)
{
    if (!udp.EncodedAudio.TryTake(out var bytes, 250))
        continue;
    var packet = UDPVoicePacket.DecodeVoicePacket(bytes);
    Check(packet != null, "upstream decoder rejected a relayed voice packet");
    var audio = Encoding.ASCII.GetString(packet.AudioPart1Bytes);
    if (packet.OriginalClientGuid == peerGuid && audio.StartsWith("RUSTVOICE"))
    {
        Check(packet.Frequencies.Length == 1 && packet.Frequencies[0] == 251000000,
            $"relayed packet frequency was {string.Join(",", packet.Frequencies)}");
        Check(packet.Modulations.Length == 1 && packet.Modulations[0] == (byte)Modulation.AM,
            $"relayed packet modulation was {string.Join(",", packet.Modulations)}");
        received++;
        Console.WriteLine($"{{\"step\":\"voice-received\",\"count\":{received},\"packet_number\":{packet.PacketNumber}}}");
    }
}

Check(received == 3, $"received {received}/3 relayed packets from the Rust peer");
Console.WriteLine("PASS: stock TCP/UDP handlers completed SYNC, EAM Blue auth, radio update and 3+3 voice packets against the server under test");

await tcp.RequestDisconnectAsync();
udp.RequestStop();
Environment.Exit(0);

sealed class Recorder : IHandle<TCPClientStatusMessage>, IHandle<EAMConnectedMessage>,
    IHandle<EAMDisconnectMessage>, IHandle<InvalidServerVersionMessage>
{
    public bool Connected { get; private set; }
    public int? EamCoalition { get; private set; }
    public bool EamDisconnected { get; private set; }
    public string VersionMismatch { get; private set; }

    public Task HandleAsync(TCPClientStatusMessage message, CancellationToken cancellationToken)
    {
        if (message.Connected)
            Connected = true;
        return Task.CompletedTask;
    }

    public Task HandleAsync(EAMConnectedMessage message, CancellationToken cancellationToken)
    {
        EamCoalition = message.ClientCoalition;
        return Task.CompletedTask;
    }

    public Task HandleAsync(EAMDisconnectMessage message, CancellationToken cancellationToken)
    {
        EamDisconnected = true;
        return Task.CompletedTask;
    }

    public Task HandleAsync(InvalidServerVersionMessage message, CancellationToken cancellationToken)
    {
        VersionMismatch = message.ServerVersion;
        return Task.CompletedTask;
    }
}
