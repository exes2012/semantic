using System.IO.Pipes;
using System.Text;

namespace Semantic.Daemon;

/// <summary>
/// Multi-client asynchronous Windows Named Pipe NDJSON RPC server.
/// Loops <see cref="StreamReader.ReadLineAsync(CancellationToken)"/> per connection until EOF so both
/// persistent sessions and one-shot CLI clients work seamlessly.
/// </summary>
internal sealed class NamedPipeRpcServer : IAsyncDisposable
{
    private static readonly UTF8Encoding _utf8NoBom = new(encoderShouldEmitUTF8Identifier: false);

    private readonly string _pipeName;
    private readonly RpcDispatcher _dispatcher;
    private readonly Action _onShutdown;
    private readonly CancellationTokenSource _cts = new();
    private readonly ClientTaskTracker _clients = new();
    private Task? _acceptLoop;

    public NamedPipeRpcServer(string pipeName, RpcDispatcher dispatcher, Action onShutdown)
    {
        _pipeName = pipeName;
        _dispatcher = dispatcher;
        _onShutdown = onShutdown;
    }

    public string PipeName => _pipeName;

    /// <summary>
    /// Creates the first kernel pipe listener synchronously so clients can connect immediately once the
    /// method returns, then pumps incoming connections asynchronously until cancelled.
    /// </summary>
    public void Start(CancellationToken externalCt)
    {
        CancellationTokenSource linked = CancellationTokenSource.CreateLinkedTokenSource(_cts.Token, externalCt);
        NamedPipeServerStream firstPipe = CreateServerStream();
        _acceptLoop = Task.Run(() => AcceptLoopAsync(firstPipe, linked), CancellationToken.None);
    }

    private NamedPipeServerStream CreateServerStream() =>
        new(
            _pipeName,
            PipeDirection.InOut,
            NamedPipeServerStream.MaxAllowedServerInstances,
            PipeTransmissionMode.Byte,
            PipeOptions.Asynchronous);

    private async Task AcceptLoopAsync(NamedPipeServerStream initialPipe, CancellationTokenSource linked)
    {
        CancellationToken ct = linked.Token;
        NamedPipeServerStream? pending = initialPipe;
        try
        {
            while (!ct.IsCancellationRequested)
            {
                NamedPipeServerStream server = pending ?? CreateServerStream();
                pending = null;

                try
                {
                    await server.WaitForConnectionAsync(ct).ConfigureAwait(false);
                }
                catch (OperationCanceledException)
                {
                    await server.DisposeAsync().ConfigureAwait(false);
                    break;
                }
                catch (IOException ex)
                {
                    await Console.Error.WriteLineAsync($"[pipe] wait failed: {ex.Message}").ConfigureAwait(false);
                    await server.DisposeAsync().ConfigureAwait(false);
                    continue;
                }

                // Immediately pre-create the next listener instance so concurrent callers never hit ERROR_PIPE_BUSY.
                if (!ct.IsCancellationRequested)
                {
                    try { pending = CreateServerStream(); }
                    catch (IOException ex)
                    {
                        await Console.Error.WriteLineAsync($"[pipe] listener pre-create failed: {ex.Message}").ConfigureAwait(false);
                    }
                }

                _clients.Run(() => HandleClientAsync(server, ct));
            }
        }
        finally
        {
            if (pending is not null) await pending.DisposeAsync().ConfigureAwait(false);
            linked.Dispose();
        }
    }

    private async Task HandleClientAsync(NamedPipeServerStream stream, CancellationToken ct)
    {
        await using (stream.ConfigureAwait(false))
        {
            using var reader = new StreamReader(stream, _utf8NoBom, detectEncodingFromByteOrderMarks: false, bufferSize: 8192, leaveOpen: true);
            await using var writer = new StreamWriter(stream, _utf8NoBom, bufferSize: 8192, leaveOpen: true)
            {
                NewLine = "\n",
                AutoFlush = false,
            };

            try
            {
                while (!ct.IsCancellationRequested && stream.IsConnected)
                {
                    string? line = await reader.ReadLineAsync(ct).ConfigureAwait(false);
                    if (line is null) break;
                    if (string.IsNullOrWhiteSpace(line)) continue;

                    bool shutdown = await ProcessLineAsync(line, writer, ct).ConfigureAwait(false);
                    if (shutdown)
                    {
                        _onShutdown();
                        break;
                    }
                }
            }
            catch (OperationCanceledException) { }
            catch (IOException ex)
            {
                await Console.Error.WriteLineAsync($"[pipe] client io closed: {ex.Message}").ConfigureAwait(false);
            }
        }
    }

    private async Task<bool> ProcessLineAsync(string line, StreamWriter writer, CancellationToken ct)
    {
        RpcResponse response;
        bool shutdownRequested = false;

        if (!RpcJson.TryParseRequest(line, out RpcRequest? request, out string? parseError))
            response = new RpcResponse(null, Error: new RpcError(-32700, parseError!));
        else
            (response, shutdownRequested) = await _dispatcher.DispatchAsync(request!, ct).ConfigureAwait(false);

        string encoded = RpcJson.SerializeResponse(response);
        await writer.WriteLineAsync(encoded.AsMemory(), ct).ConfigureAwait(false);
        await writer.FlushAsync(ct).ConfigureAwait(false);
        return shutdownRequested;
    }

    public async ValueTask DisposeAsync()
    {
        if (!_clients.TryBeginDispose()) return;
        await _cts.CancelAsync().ConfigureAwait(false);
        if (_acceptLoop is not null)
        {
            try { await _acceptLoop.ConfigureAwait(false); }
            catch (OperationCanceledException) { }
        }
        await _clients.DrainAsync().ConfigureAwait(false);
        _cts.Dispose();
    }
}
