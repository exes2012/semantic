#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Globalization;
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests
{
    [Fact]
    public async Task FileDependenciesAndCyclesReturnBoundedGraphPages()
    {
        string path = Path.Combine(_root, "Cycle.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public static class Cycle { public static int A() => B(); public static int B() => A(); }");
        _host.ReloadFromDisk(path);
        SymbolHit a = await FindSymbol("A", hit => hit.Name.StartsWith("Fixture.Cycle.A", StringComparison.Ordinal));
        AgentResult callers = await _host.ReadAsync(new AgentRequest(Target: a.Id, View: "callers",
            Arguments: Arguments("{\"depth\":6}")));
        Assert.Equal("ok", callers.Status);
        ResultPage<object> dependencies = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: "Calculator.cs", View: "dependencies"))).Data);
        JsonElement item = JsonSerializer.SerializeToElement(dependencies.Items)[0];
        Assert.True(item.TryGetProperty("uses", out _));
        Assert.True(item.TryGetProperty("usedBy", out _));
    }

    [Fact]
    public async Task ChangesReportModifiedAddedAndRemovedSymbolsByEpoch()
    {
        JsonElement beforeStatus = JsonSerializer.SerializeToElement((await _host.WorkspaceAsync(new AgentRequest(Action: "status"))).Data);
        long before = beforeStatus.GetProperty("epoch").GetInt64();
        string calculator = Path.Combine(_root, "Calculator.cs");
        string original = await File.ReadAllTextAsync(calculator);
        await File.WriteAllTextAsync(calculator, original.Replace("a + b", "a + b + 1", StringComparison.Ordinal));
        _host.ReloadFromDisk(calculator);
        JsonElement changes = JsonSerializer.SerializeToElement((await _host.WorkspaceAsync(
            new AgentRequest(Action: "changes", Target: before.ToString(CultureInfo.InvariantCulture)))).Data);
        JsonElement changedSymbols = changes.GetProperty("changedSymbols");
        Assert.Single(changedSymbols.EnumerateArray());
        Assert.Equal("modified", changedSymbols[0].GetProperty("change").GetString());
        Assert.Contains("Calculator.cs", changedSymbols[0].GetProperty("file").GetString(), StringComparison.Ordinal);

        long fileEpoch = changes.GetProperty("epoch").GetInt64();
        string added = Path.Combine(_root, "AddedLater.cs");
        await File.WriteAllTextAsync(added, "namespace Fixture; public sealed class AddedLater { }");
        _host.ReloadFromDisk(added);
        File.Delete(added);
        _host.ReloadFromDisk(added);
        JsonElement fileChanges = JsonSerializer.SerializeToElement((await _host.WorkspaceAsync(
            new AgentRequest(Action: "changes", Target: fileEpoch.ToString(CultureInfo.InvariantCulture)))).Data);
        Assert.Contains("AddedLater.cs", fileChanges.GetProperty("addedFiles").EnumerateArray().Select(item => item.GetString()));
        Assert.Contains("AddedLater.cs", fileChanges.GetProperty("removedFiles").EnumerateArray().Select(item => item.GetString()));
    }

    [Fact]
    public async Task ChangesRefuseAnEvictedEpoch()
    {
        JsonElement status = JsonSerializer.SerializeToElement((await _host.WorkspaceAsync(new AgentRequest(Action: "status"))).Data);
        long initial = status.GetProperty("epoch").GetInt64();
        string path = Path.Combine(_root, "Other.cs");
        string source = await File.ReadAllTextAsync(path);
        for (int index = 0; index < 12; index++)
        {
            source = source.Replace("=> 1", $"=> {index + 2}", StringComparison.Ordinal);
            await File.WriteAllTextAsync(path, source);
            _host.ReloadFromDisk(path);
        }
        JsonElement changes = JsonSerializer.SerializeToElement((await _host.WorkspaceAsync(
            new AgentRequest(Action: "changes", Target: initial.ToString(CultureInfo.InvariantCulture)))).Data);
        Assert.Equal("too-old", changes.GetProperty("status").GetString());
    }

    [Fact]
    public async Task TypeMembersAndFilteredDiagnosticsAreServedByReadContracts()
    {
        SymbolHit type = await FindSymbol("Calculator", hit => hit.Name == "Fixture.Calculator");
        ResultPage<object> members = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: type.Id, View: "members"))).Data);
        JsonElement memberItems = JsonSerializer.SerializeToElement(members.Items);
        Assert.Contains(memberItems.EnumerateArray(), item => item.GetProperty("name").GetString() == "Add");
        Assert.Contains(memberItems.EnumerateArray(), item => item.GetProperty("name").GetString() == "Value");

        string path = Path.Combine(_root, "Diagnostics.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public static class Diagnostics { #warning CUSTOM001 public static int Value = 1; }");
        _host.ReloadFromDisk(path);
        AgentResult warningResult = await _host.ReadAsync(new AgentRequest(Target: "Diagnostics.cs", View: "diagnostics",
            Arguments: Arguments("{\"severity\":\"warning\",\"code\":\"CS1030\"}")));
        Assert.Equal("ok", warningResult.Status);
        JsonElement warningData = JsonSerializer.SerializeToElement(warningResult.Data);
        Assert.Contains("CS1030", warningData.GetProperty("diagnostics").ToString(), StringComparison.Ordinal);

        string project = await File.ReadAllTextAsync(Path.Combine(_root, "Fixture.csproj"));
        await File.WriteAllTextAsync(Path.Combine(_root, "Fixture.csproj"), project.Replace("</PropertyGroup>", "<NoWarn>CS1030</NoWarn></PropertyGroup>", StringComparison.Ordinal));
        await _host.ReloadSolutionAsync("Debug");
        AgentResult suppressedResult = await _host.ReadAsync(new AgentRequest(Target: "Diagnostics.cs", View: "diagnostics",
            Arguments: Arguments("{\"severity\":\"warning\",\"code\":\"CS1030\"}")));
        JsonElement suppressedData = JsonSerializer.SerializeToElement(suppressedResult.Data);
        Assert.DoesNotContain("CS1030", suppressedData.GetProperty("diagnostics").ToString(), StringComparison.Ordinal);
        Assert.True(suppressedData.GetProperty("suppressed").GetInt32() >= 0);
    }

    [Fact]
    public async Task DiagnosticsReadDoesNotSilentlyStopAtOneHundredItems()
    {
        string path = Path.Combine(_root, "ManyDiagnostics.cs");
        string warnings = string.Join(Environment.NewLine,
            Enumerable.Range(0, 120).Select(index => $"#warning CUSTOM{index:000}"));
        await File.WriteAllTextAsync(path, $"namespace Fixture;{Environment.NewLine}{warnings}{Environment.NewLine}public static class ManyDiagnostics {{ }}");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "ManyDiagnostics.cs", View: "diagnostics",
            Arguments: Arguments("{\"severity\":\"warning\",\"code\":\"CS1030\"}")));
        Assert.Equal("ok", result.Status);
        JsonElement data = JsonSerializer.SerializeToElement(result.Data);

        JsonElement diagnostics = data.GetProperty("diagnostics");
        Assert.True(diagnostics.GetProperty("total").GetInt32() >= 120);
        Assert.True(diagnostics.GetProperty("returned").GetInt32() <= 100);
        Assert.True(diagnostics.GetProperty("truncated").GetBoolean());
        Assert.Equal(100, diagnostics.GetProperty("nextOffset").GetInt32());
    }

    [Fact]
    public async Task VerificationDeltaContinuationUsesOneStableSnapshot()
    {
        string path = Path.Combine(_root, "Delta.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public static class Delta { }");
        _host.ReloadFromDisk(path);
        await _host.VerifyAsync(new AgentRequest(View: "affected", Target: "Delta.cs", Scope: "file"));

        string warnings = string.Join(Environment.NewLine,
            Enumerable.Range(0, 120).Select(index => $"#warning DELTA{index:000}"));
        await File.WriteAllTextAsync(path,
            $"namespace Fixture;{Environment.NewLine}{warnings}{Environment.NewLine}public static class Delta {{ }}");
        _host.ReloadFromDisk(path);

        AgentResult first = await _host.VerifyAsync(new AgentRequest(View: "affected", Target: "Delta.cs",
            Scope: "file", Collection: "diagnosticDelta.added", Limit: 50));
        JsonElement firstData = JsonSerializer.SerializeToElement(first.Data);
        JsonElement firstPage = firstData.GetProperty("diagnosticDelta").GetProperty("added");
        Assert.True(firstPage.GetProperty("total").GetInt32() >= 120);
        Assert.Equal(50, firstPage.GetProperty("returned").GetInt32());
        Assert.True(firstPage.GetProperty("truncated").GetBoolean());
        Assert.Equal(50, firstPage.GetProperty("nextOffset").GetInt32());
        Assert.Contains(first.Next ?? Array.Empty<string>(), next =>
            next.Contains("--collection diagnosticDelta.added --offset 50 --limit 50", StringComparison.Ordinal));

        AgentResult second = await _host.VerifyAsync(new AgentRequest(View: "affected", Target: "Delta.cs",
            Scope: "file", Collection: "diagnosticDelta.added", Offset: 50, Limit: 50));
        JsonElement secondPage = JsonSerializer.SerializeToElement(second.Data)
            .GetProperty("diagnosticDelta").GetProperty("added");
        Assert.Equal(firstPage.GetProperty("total").GetInt32(), secondPage.GetProperty("total").GetInt32());
        Assert.Equal(50, secondPage.GetProperty("returned").GetInt32());
        Assert.Equal(100, secondPage.GetProperty("nextOffset").GetInt32());

        AgentResult final = await _host.VerifyAsync(new AgentRequest(View: "affected", Target: "Delta.cs",
            Scope: "file", Collection: "diagnosticDelta.added", Offset: 100, Limit: 50));
        JsonElement finalPage = JsonSerializer.SerializeToElement(final.Data)
            .GetProperty("diagnosticDelta").GetProperty("added");
        Assert.False(finalPage.GetProperty("truncated").GetBoolean());
        Assert.Equal(finalPage.GetProperty("total").GetInt32() - 100,
            finalPage.GetProperty("returned").GetInt32());
        Assert.Null(final.Next);
    }
}

