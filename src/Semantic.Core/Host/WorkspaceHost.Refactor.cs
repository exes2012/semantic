#pragma warning disable CA1502, CA1506 // Lean semantic refactor dispatcher and in-memory preview/commit/undo transactions.
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private sealed record PendingChange(
        string Operation,
        string Target,
        IReadOnlyDictionary<string, string?> Preimages,
        IReadOnlyDictionary<string, string> PreparedWrites,
        IReadOnlyList<string>? PreparedDeletes,
        SemanticReceipt Receipt,
        DateTimeOffset Created,
        string? OldName = null,
        string? NewName = null,
        IReadOnlyList<string>? AddedImports = null,
        IReadOnlyList<string>? AmbiguousImports = null);

    private sealed record CommittedChange(
        string Transaction,
        string Operation,
        IReadOnlyDictionary<string, string?> Before,
        IReadOnlyDictionary<string, string?> After,
        DateTimeOffset Created);

    private static readonly string[] _degradedEditSkipped = ["semantic-auto-import", "roslyn-compile-verify"];
    private readonly ConcurrentDictionary<string, PendingChange> _pending = new();
    private readonly ConcurrentDictionary<string, CommittedChange> _undo = new();
    private readonly ConcurrentQueue<string> _undoOrder = new();
    private readonly SemaphoreSlim _transactionGate = new(1, 1);
    private readonly SemaphoreSlim _mutationGate = new(1, 1);

    /// <summary>Previews, applies, commits, or undoes high-leverage semantic refactorings.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> RefactorAsync(AgentRequest request, CancellationToken ct = default)
    {
        await _mutationGate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            return await RefactorCoreAsync(request, ct).ConfigureAwait(false);
        }
        finally
        {
            _mutationGate.Release();
        }
    }

    private async Task<AgentResult> RefactorCoreAsync(AgentRequest request, CancellationToken ct)
    {
        FlushPendingDiskChanges();
        PruneExpiredPreviews();

        if (request.Mode?.Trim().ToLowerInvariant() is "apply" or "execute" or "write" or "run")
            request = request with { Mode = "commit" };

        string? operation = (request.Operation ?? request.Action)?.Trim().ToLowerInvariant();
        if (string.IsNullOrEmpty(operation) && request.Arguments is JsonElement inferArgs && inferArgs.ValueKind == JsonValueKind.Object)
        {
            if (inferArgs.TryGetProperty("edits", out _) ||
                inferArgs.TryGetProperty("oldText", out _) ||
                inferArgs.TryGetProperty("old_text", out _) ||
                inferArgs.TryGetProperty("code", out _) ||
                inferArgs.TryGetProperty("newText", out _) ||
                inferArgs.TryGetProperty("new_text", out _))
            {
                operation = "edit";
            }
        }
        if (operation == "apply" && request.Target?.StartsWith("tx:", StringComparison.Ordinal) == true)
            operation = "commit";

        if (string.IsNullOrWhiteSpace(request.Target) && operation is "commit" or "undo" &&
            (Arg(request.Arguments ?? default, "transaction") ?? Arg(request.Arguments ?? default, "token")) is { } txArg)
        {
            request = request with { Target = txArg };
        }

        bool isSyntaxCapableEdit = operation is "edit" or "apply_patch" or "patch" or "add_member" or "insert" or "replace" or "create_file" or "delete_file";
        if (Degraded && operation is not ("commit" or "undo") && !isSyntaxCapableEdit)
        {
            return new AgentResult("error",
                DegradedMessage(), new { autoRestore = AutoRestore, degradedReasons = DegradedReasons() },
                Degraded: true);
        }

        if (operation == "commit") return await CommitAsync(request.Target, ct).ConfigureAwait(false);
        if (operation == "undo") return await UndoAsync(request.Target, ct).ConfigureAwait(false);

        if (operation is "edit" or "apply_patch" or "patch" or "add_member" or "insert" or "replace" or "create_file")
        {
            bool hasBatchEdits = request.Arguments is JsonElement argObj &&
                argObj.ValueKind == JsonValueKind.Object &&
                argObj.TryGetProperty("edits", out JsonElement editsEl) &&
                editsEl.ValueKind == JsonValueKind.Array &&
                editsEl.GetArrayLength() > 0;
            if (!hasBatchEdits && string.IsNullOrWhiteSpace(request.Target))
                return AgentResult.Error("refactor(operation=\"edit\") requires target or a non-empty arguments.edits array.");
            return await HandleSemanticEditAsync(operation, request, ct).ConfigureAwait(false);
        }

        if (string.IsNullOrWhiteSpace(operation) || string.IsNullOrWhiteSpace(request.Target))
            return AgentResult.Error("operation and target are required.");
        if (operation == "auto_import")
            return await PrepareOrCommitAutoImportAsync(request, ct).ConfigureAwait(false);
        if (operation is "code_action" or "code-action")
            return await HandleCodeActionRefactorAsync(request, ct).ConfigureAwait(false);
        if (operation == "delete_file")
            return await PrepareOrCommitDeleteFileAsync(request, ct).ConfigureAwait(false);

        RefactorOperationDescriptor? descriptor = RefactorOperations.Find(operation);
        if (descriptor is null || !descriptor.AvailableDirectly)
        {
            return AgentResult.Error($"Refactoring operation '{operation}' is not supported.",
                "Supported operations: edit, rename, change_signature, safe_delete, delete_file, auto_import, code_action, commit, undo.");
        }

        JsonElement args = request.Arguments ?? JsonDocument.Parse("{}").RootElement.Clone();
        foreach (string requiredArg in descriptor.RequiredArguments)
        {
            if (string.IsNullOrWhiteSpace(Arg(args, requiredArg)))
                return AgentResult.Error($"{operation} requires arguments.{requiredArg}.");
        }

        string target = await ResolveRefactorTargetAsync(request.Target!, ct).ConfigureAwait(false);
        if (string.IsNullOrEmpty(target))
            return AgentResult.Error($"Target not found: {request.Target}");

        IReadOnlyDictionary<string, string>? preparedWrites;
        IReadOnlyList<string>? preparedDeletes = null;
        string? oldName = null;
        string? newNameForReceipt = null;

        if (operation == "rename")
        {
            string newName = Arg(args, "newName")!.Trim();
            if (!SyntaxFacts.IsValidIdentifier(newName))
                return AgentResult.Error($"'{newName}' is not a valid C# identifier.");
            (preparedWrites, oldName) = await PrepareRenameWithOldNameAsync(target, newName, ct).ConfigureAwait(false);
            newNameForReceipt = newName;
            if (preparedWrites.Count == 0 && (preparedDeletes?.Count ?? 0) == 0) return AgentResult.Error("Rename produced no source changes.");
            if (Arg(args, "renameFile") is not "false")
                (preparedWrites, preparedDeletes) = await RenameTypeFileAsync(target, newName, preparedWrites, ct).ConfigureAwait(false);
        }
        else if (operation == "safe_delete")
        {
            (IReadOnlyDictionary<string, string> writes, string? error) = await PrepareSafeDeleteAsync(target, ct).ConfigureAwait(false);
            if (error is not null) return AgentResult.Error(error);
            preparedWrites = writes;
        }
        else if (operation == "change_signature")
        {
            string declaration = Arg(args, "declaration")!;
            (IReadOnlyDictionary<string, string> writes, string? error) =
                await PrepareChangeSignatureAsync(target, declaration, args, ct).ConfigureAwait(false);
            if (error is not null) return AgentResult.Error(error);
            preparedWrites = writes;
        }
        else
        {
            return AgentResult.Error($"Refactoring operation '{operation}' is not supported.");
        }

        return await StageOrCommitAsync(operation, request.Target!, preparedWrites, preparedDeletes, request, args, ct,
                oldName, newNameForReceipt)
            .ConfigureAwait(false);
    }

    private async Task<AgentResult> PrepareOrCommitAutoImportAsync(AgentRequest request, CancellationToken ct)
    {
        SyncDocumentIfChangedOnDisk(request.Target);
        Document? doc = FindDocument(request.Target!);
        if (doc?.FilePath is null) return AgentResult.Error($"Document not found: {request.Target}");

        (string? updatedText, IReadOnlyList<string> addedNamespaces, string? error) =
            await AutoImportFixer.FixMissingUsingsAsync(doc, ct).ConfigureAwait(false);
        if (error is not null) return AgentResult.Error(error);
        if (updatedText is null || addedNamespaces.Count == 0)
            return Ok("No missing usings detected.", new { target = request.Target, addedNamespaces = Array.Empty<string>() });

        var writes = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase) { [doc.FilePath] = updatedText };
        JsonElement args = request.Arguments ?? JsonDocument.Parse("{}").RootElement.Clone();
        return await StageOrCommitAsync("auto_import", request.Target!, writes, null, request, args, ct).ConfigureAwait(false);
    }

    private async Task<AgentResult> HandleCodeActionRefactorAsync(AgentRequest request, CancellationToken ct)
    {
        SyncDocumentIfChangedOnDisk(request.Target);
        JsonElement args = request.Arguments ?? default;
        string? diagnosticId = Arg(args, "diagnosticId") ?? Arg(args, "code");
        string? title = Arg(args, "title");
        bool commit = IsCommitMode(request, args);
        if (!commit)
        {
            IReadOnlyList<AvailableCodeAction> actions = await GetAvailableCodeActionsAsync(request.Target!, ct).ConfigureAwait(false);
            return Ok($"Found {actions.Count} applicable Roslyn code action(s).", actions);
        }

        EditResult applied = await ApplyAnalyzerFixesAsync(request.Target!, diagnosticId, title, ct).ConfigureAwait(false);
        return Wrap(applied);
    }

    private async Task<AgentResult> StageOrCommitAsync(
        string operation, string displayTarget,
        IReadOnlyDictionary<string, string> preparedWrites, IReadOnlyList<string>? preparedDeletes,
        AgentRequest request, JsonElement args, CancellationToken ct,
        string? oldName = null, string? newName = null,
        IReadOnlyList<string>? addedImports = null, IReadOnlyList<string>? ambiguousImports = null)
    {
        if (preparedWrites.Count == 0 && (preparedDeletes?.Count ?? 0) == 0)
            return AgentResult.Error($"{operation} produced no source changes.");

        Dictionary<string, string?> preimages = SnapshotSources(preparedWrites.Keys.Concat(preparedDeletes ?? Array.Empty<string>()));
        bool hasAnyDiff = (preparedDeletes?.Count ?? 0) > 0 ||
            preparedWrites.Any(pair => !preimages.TryGetValue(pair.Key, out string? before) || !string.Equals(before, pair.Value, StringComparison.Ordinal));
        if (!hasAnyDiff)
            return AgentResult.Error($"{operation} produced no source changes.");

        string tx = "tx:" + Guid.NewGuid().ToString("N")[..12];
        SemanticReceipt receipt = CreateSemanticReceipt(preimages, preparedWrites, preparedDeletes);

        _pending[tx] = new PendingChange(operation, displayTarget, preimages, preparedWrites, preparedDeletes,
            receipt, DateTimeOffset.UtcNow, oldName, newName, addedImports, ambiguousImports);
        if (IsCommitMode(request, args))
            return await CommitAsync(tx, ct).ConfigureAwait(false);

        string[] files = preparedWrites.Keys.Concat(preparedDeletes ?? Array.Empty<string>()).Select(Relative).ToArray();
        string[] diff = BuildUnifiedDiff(preimages, preparedWrites, preparedDeletes);
        return Ok("Refactoring prepared; no files changed.",
            new RefactorPreview(
                tx,
                operation,
                files.Length,
                files,
                diff,
                $"Prepared {operation} for {displayTarget}.",
                receipt,
                addedImports,
                ambiguousImports));
    }

    private async Task<string> ResolveRefactorTargetAsync(string rawTarget, CancellationToken ct)
    {
        string target = ExpandHandle(rawTarget);
        if (await GetSymbolAsync(target, false, ct).ConfigureAwait(false) is not null) return target;
        string? resolved = await SymbolAtFileLineAsync(target, ct).ConfigureAwait(false)
            ?? await FindSymbolByNameOrFqnAsync(target, ct).ConfigureAwait(false);
        return resolved ?? "";
    }

    private async Task<(IReadOnlyDictionary<string, string> Writes, string? OldName)> PrepareRenameWithOldNameAsync(
        string symbolId, string newName, CancellationToken ct)
    {
        (ISymbol? symbol, _) = await ResolveAsync(symbolId, ct).ConfigureAwait(false);
        if (symbol is null || string.Equals(symbol.Name, newName, StringComparison.Ordinal))
            return (new Dictionary<string, string>(), null);
        Solution oldSolution = CurrentSolution;
        Solution newSolution = await Renamer.RenameSymbolAsync(oldSolution, symbol,
            new SymbolRenameOptions(), newName, ct).ConfigureAwait(false);
        var writes = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (ProjectChanges projectChange in newSolution.GetChanges(oldSolution).GetProjectChanges())
            foreach (DocumentId documentId in projectChange.GetChangedDocuments())
            {
                Document? document = newSolution.GetDocument(documentId);
                if (document?.FilePath is not null)
                    writes[document.FilePath] = (await document.GetTextAsync(ct).ConfigureAwait(false)).ToString();
            }
        return (writes, symbol.Name);
    }

    private async Task<(IReadOnlyDictionary<string, string> Writes, IReadOnlyList<string> Deletes)> RenameTypeFileAsync(
        string symbolId, string newName, IReadOnlyDictionary<string, string> writes, CancellationToken ct)
    {
        (ISymbol? symbol, _) = await ResolveAsync(symbolId, ct).ConfigureAwait(false);
        if (symbol is not INamedTypeSymbol { ContainingType: null } type) return (writes, Array.Empty<string>());
        string[] files = type.Locations
            .Where(location => location.IsInSource && location.SourceTree?.FilePath is { Length: > 0 })
            .Select(location => location.SourceTree!.FilePath)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        string? oldPath = files.FirstOrDefault(path =>
            string.Equals(Path.GetFileNameWithoutExtension(path), type.Name, StringComparison.Ordinal));
        if (oldPath is null || files.Length != 1) return (writes, Array.Empty<string>());
        string newPath = Path.Combine(Path.GetDirectoryName(oldPath)!, newName + Path.GetExtension(oldPath));
        if (File.Exists(newPath)) return (writes, Array.Empty<string>());
        var moved = new Dictionary<string, string>(writes, StringComparer.OrdinalIgnoreCase);
        if (!moved.Remove(oldPath, out string? text))
            text = await File.ReadAllTextAsync(oldPath, ct).ConfigureAwait(false);
        moved[newPath] = text;
        return (moved, [oldPath]);
    }

    private async Task<(IReadOnlyDictionary<string, string> writes, string? error)> PrepareSafeDeleteAsync(
        string symbolId, CancellationToken ct)
    {
        (ISymbol? symbol, SyntaxNode? node) = await ResolveAsync(symbolId, ct).ConfigureAwait(false);
        if (symbol is null || node is null) return (new Dictionary<string, string>(), "Symbol not found.");
        IEnumerable<ReferencedSymbol> references = await SymbolFinder.FindReferencesAsync(symbol, CurrentSolution, ct).ConfigureAwait(false);
        List<ReferenceLocation> external = references.SelectMany(r => r.Locations)
            .Where(l => l.Location.SourceTree != node.SyntaxTree || !node.FullSpan.Contains(l.Location.SourceSpan))
            .Take(10).ToList();
        if (external.Count > 0)
            return (new Dictionary<string, string>(), $"Safe delete rejected: {external.Count} live reference(s) remain. Read references first.");

        Document? document = CurrentSolution.GetDocument(node.SyntaxTree);
        SyntaxNode? root = document is null ? null : await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        if (document?.FilePath is null || root is null) return (new Dictionary<string, string>(), "Source document not found.");

        SyntaxNode removable = node is VariableDeclaratorSyntax variable && variable.Parent?.Parent is FieldDeclarationSyntax field &&
            field.Declaration.Variables.Count == 1 ? field : node;
        SyntaxNode? changed = root.RemoveNode(removable, SyntaxRemoveOptions.KeepExteriorTrivia);
        if (changed is null) return (new Dictionary<string, string>(), "Could not remove declaration.");
        Document formatted = await Formatter.FormatAsync(document.WithSyntaxRoot(changed), cancellationToken: ct).ConfigureAwait(false);
        return (new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase)
        { [document.FilePath] = (await formatted.GetTextAsync(ct).ConfigureAwait(false)).ToString() }, null);
    }

    private async Task<AgentResult> CommitAsync(string? token, CancellationToken ct)
    {
        if (token is null || !_pending.TryRemove(token, out PendingChange? pending))
            return AgentResult.Error("Unknown or expired transaction.");

        IEnumerable<string> lockPaths = pending.PreparedWrites.Keys
            .Concat(pending.Preimages.Keys)
            .Concat(pending.PreparedDeletes ?? Array.Empty<string>());
        using IDisposable transactionLocks = await AcquireTransactionLocksAsync(lockPaths, ct).ConfigureAwait(false);

        List<string> conflicts = ChangedPreimages(pending.Preimages);
        if (conflicts.Count > 0)
        {
            _pending[token] = pending;
            return AgentResult.Error("Target source changed since preview; no files were written.",
                $"Changed: {string.Join(", ", conflicts.Take(5))}");
        }

        try
        {
            ApplyPreparedWrites(pending.PreparedWrites, pending.Preimages, pending.PreparedDeletes);
        }
#pragma warning disable CA1031 // Commit is the transaction boundary and must roll back before returning an error result.
        catch (Exception ex)
        {
            RestoreChangedSources(pending.Preimages);
            _pending[token] = pending;
            return AgentResult.Error($"Refactoring failed and changed source files were rolled back: {ex.Message}");
        }
#pragma warning restore CA1031

        Dictionary<string, string?> afterImages = SnapshotSources(pending.Preimages.Keys);
        _undo[token] = new CommittedChange(token, pending.Operation, pending.Preimages, afterImages, DateTimeOffset.UtcNow);
        _undoOrder.Enqueue(token);
        while (_undoOrder.Count > 10 && _undoOrder.TryDequeue(out string? expired))
            _undo.TryRemove(expired, out _);

        string[] files = pending.PreparedWrites.Keys
            .Concat(pending.PreparedDeletes ?? Array.Empty<string>())
            .Select(Relative).ToArray();
        string[] existingFiles = pending.PreparedWrites.Keys.Where(File.Exists).ToArray();
        IReadOnlyList<string> diagnostics = Degraded
            ? Array.Empty<string>()
            : await GetDiagnosticsForFilesAsync(existingFiles, ct).ConfigureAwait(false);
        IReadOnlyList<string> hints = Degraded
            ? Array.Empty<string>()
            : await EnrichDiagnosticsAsync(diagnostics, ct).ConfigureAwait(false);
        string[] diff = BuildUnifiedDiff(pending.Preimages, pending.PreparedWrites, pending.PreparedDeletes)
            .Take(45).ToArray();
        string importNote = pending.AddedImports is { Count: > 0 }
            ? $" Auto-imported: {string.Join(", ", pending.AddedImports)}."
            : string.Empty;
        string degradedNote = Degraded
            ? (AutoRestore is { Attempted: true, Succeeded: false } ? $" ({DegradedMessage()}; semantic auto-import and verification skipped)" : " (degraded syntax-only workspace; semantic auto-import and verification skipped)")
            : string.Empty;
        string message = $"Applied {pending.Operation} across {pending.PreparedWrites.Count} document(s){CommitFileNote(pending.Preimages, pending.PreparedDeletes)}." +
            importNote + degradedNote + (Degraded ? string.Empty : CompileNote(diagnostics));

        return new AgentResult("applied", message, new
        {
            undoId = token,
            oldName = pending.OldName,
            newName = pending.NewName,
            addedImports = pending.AddedImports,
            ambiguousImports = pending.AmbiguousImports,
            checksSkipped = Degraded ? _degradedEditSkipped : null,
            degradedReasons = DegradedReasons(),
            diff,
            hints = hints.Count > 0 ? hints : null,
            receipt = new
            {
                operation = pending.Operation,
                files,
                evidence = pending.Receipt,
                diagnostics = diagnostics.Take(25),
                configuration = Configuration,
                solutionEpoch = SolutionEpoch,
            },
        }, new VersionStamp(SolutionEpoch), Degraded: Degraded);
    }

    private async Task<AgentResult> UndoAsync(string? token, CancellationToken ct)
    {
        CommittedChange? committed = null;
        string? targetToken = token;
        if (string.IsNullOrWhiteSpace(targetToken) || !_undo.TryGetValue(targetToken, out committed))
        {
            string? lastTx = _undoOrder.Reverse().FirstOrDefault(tx => _undo.ContainsKey(tx));
            if (lastTx is not null && _undo.TryGetValue(lastTx, out committed))
                targetToken = lastTx;
        }
        if (committed is null || targetToken is null)
            return AgentResult.Error("Unknown or expired committed transaction.");

        using IDisposable transactionLocks = await AcquireTransactionLocksAsync(
            committed.Before.Keys.Concat(committed.After.Keys), ct).ConfigureAwait(false);
        try
        {
            List<string> conflicts = ChangedPreimages(committed.After);
            if (conflicts.Count > 0)
            {
                return AgentResult.Error("Committed files changed after the transaction; undo refused and no files were written.",
                    $"Changed: {string.Join(", ", conflicts.Take(5))}");
            }
            RestoreChangedSources(committed.Before);
            _undo.TryRemove(targetToken, out _);
            return new AgentResult("undone", $"Undid {committed.Operation}.", new
            {
                transaction = targetToken,
                files = committed.Before.Keys.Select(Relative).ToArray(),
                solutionEpoch = SolutionEpoch,
            }, new VersionStamp(SolutionEpoch));
        }
#pragma warning disable CA1031 // Undo reports rollback failures through the agent result contract.
        catch (Exception ex)
        {
            return AgentResult.Error($"Undo failed: {ex.Message}");
        }
#pragma warning restore CA1031
    }

    private void PruneExpiredPreviews()
    {
        DateTimeOffset now = DateTimeOffset.UtcNow;
        foreach (KeyValuePair<string, PendingChange> stale in _pending)
        {
            if (now - stale.Value.Created > TimeSpan.FromMinutes(15))
                _pending.TryRemove(stale.Key, out _);
        }
    }

    private static bool IsCommitMode(AgentRequest request, JsonElement args) =>
        string.Equals(request.Mode, "commit", StringComparison.OrdinalIgnoreCase) ||
        string.Equals(Arg(args, "mode"), "commit", StringComparison.OrdinalIgnoreCase);

    private static string? Arg(JsonElement args, string name)
    {
        if (args.ValueKind != JsonValueKind.Object || !args.TryGetProperty(name, out JsonElement value))
            return null;
        return value.ValueKind switch
        {
            JsonValueKind.String => value.GetString(),
            JsonValueKind.True => "true",
            JsonValueKind.False => "false",
            JsonValueKind.Number => value.GetRawText(),
            JsonValueKind.Null => null,
            _ => value.ToString(),
        };
    }

    private async Task<IDisposable> AcquireTransactionLocksAsync(IEnumerable<string> paths, CancellationToken ct)
    {
        string[] ordered = paths.Select(Path.GetFullPath).Distinct(StringComparer.OrdinalIgnoreCase)
            .Order(StringComparer.OrdinalIgnoreCase).ToArray();
        if (ordered.Length == 0)
        {
            await _transactionGate.WaitAsync(ct).ConfigureAwait(false);
            return new SemaphoreLease([_transactionGate]);
        }

        var acquired = new List<SemaphoreSlim>(ordered.Length);
        try
        {
            foreach (string path in ordered)
            {
                SemaphoreSlim gate = _fileLocks.GetOrAdd(path, _ => new SemaphoreSlim(1, 1));
                await gate.WaitAsync(ct).ConfigureAwait(false);
                acquired.Add(gate);
            }
            return new SemaphoreLease(acquired);
        }
        catch
        {
            foreach (SemaphoreSlim gate in acquired.AsEnumerable().Reverse()) gate.Release();
            throw;
        }
    }

    private sealed class SemaphoreLease(IReadOnlyList<SemaphoreSlim> semaphores) : IDisposable
    {
        private int _disposed;
        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) != 0) return;
            foreach (SemaphoreSlim semaphore in semaphores.Reverse()) semaphore.Release();
        }
    }

    private void ApplyPreparedWrites(IReadOnlyDictionary<string, string> writes,
        IReadOnlyDictionary<string, string?> preimages, IReadOnlyList<string>? deletes = null)
    {
        var staged = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var committed = new List<string>();
        try
        {
            foreach (KeyValuePair<string, string> entry in writes.OrderBy(x => x.Key, StringComparer.OrdinalIgnoreCase))
            {
                string directory = Path.GetDirectoryName(entry.Key)!;
                Directory.CreateDirectory(directory);
                string temp = Path.Combine(directory, $".{Path.GetFileName(entry.Key)}.{Guid.NewGuid():N}.mcptmp");
                File.WriteAllText(temp, entry.Value, _utf8NoBom);
                staged[entry.Key] = temp;
            }
            List<string> conflicts = ChangedPreimages(preimages);
            if (conflicts.Count > 0)
                throw new IOException($"Files changed while staging: {string.Join(", ", conflicts)}");
            foreach (KeyValuePair<string, string> entry in staged.OrderBy(x => x.Key, StringComparer.OrdinalIgnoreCase))
            {
                File.Move(entry.Value, entry.Key, overwrite: true);
                committed.Add(entry.Key);
            }
            foreach (string path in deletes ?? Array.Empty<string>())
            {
                if (File.Exists(path)) File.Delete(path);
                committed.Add(path);
            }
            foreach (string path in writes.Keys.Concat(deletes ?? Array.Empty<string>()))
                ReloadFromDisk(path);
        }
        catch
        {
            if (committed.Count > 0) RestoreChangedSources(preimages, committed);
            throw;
        }
        finally
        {
            foreach (string temp in staged.Values)
            {
                if (File.Exists(temp)) File.Delete(temp);
            }
        }
    }

    private static Dictionary<string, string?> SnapshotSources(IEnumerable<string> paths) => paths
        .Distinct(StringComparer.OrdinalIgnoreCase)
        .ToDictionary(path => path, path => File.Exists(path) ? File.ReadAllText(path) : null,
            StringComparer.OrdinalIgnoreCase);

    private string CommitFileNote(IReadOnlyDictionary<string, string?> preimages, IReadOnlyList<string>? deletes)
    {
        string[] created = [.. preimages.Where(pair => pair.Value is null).Select(pair => Relative(pair.Key))];
        string[] deleted = [.. (deletes ?? Array.Empty<string>()).Select(Relative)];
        return (created.Length > 0 ? $"; created {string.Join(", ", created)}" : string.Empty) +
            (deleted.Length > 0 ? $"; deleted {string.Join(", ", deleted)}" : string.Empty);
    }

    private static string CompileNote(IReadOnlyList<string> diagnostics)
    {
        int errors = diagnostics.Count(item => item.StartsWith("E ", StringComparison.Ordinal));
        return errors > 0
            ? $" {errors} compile error(s) in the changed files: see receipt.diagnostics."
            : " Changed files compile without errors in memory.";
    }

    private static List<string> ChangedPreimages(IReadOnlyDictionary<string, string?> preimages) => preimages
        .Where(kvp => kvp.Value is null ? File.Exists(kvp.Key) : !File.Exists(kvp.Key) || File.ReadAllText(kvp.Key) != kvp.Value)
        .Select(kvp => Path.GetFileName(kvp.Key)).ToList();

    private void RestoreChangedSources(IReadOnlyDictionary<string, string?> preimages, IEnumerable<string>? paths = null)
    {
        IEnumerable<string> selected = paths ?? preimages.Keys;
        foreach (string path in selected.Distinct(StringComparer.OrdinalIgnoreCase))
        {
            if (!preimages.TryGetValue(path, out string? text)) continue;
            if (text is null)
            {
                if (File.Exists(path)) File.Delete(path);
                ReloadFromDisk(path);
                continue;
            }
            if (File.Exists(path) && File.ReadAllText(path) == text) continue;
            WriteFileAtomic(path, text);
            ReloadFromDisk(path);
        }
    }
}
