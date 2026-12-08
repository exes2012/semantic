#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Core.Indexing;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class Wave32ErgonomicsTests : IDisposable
{
    private readonly string _root;
    private readonly List<string> _solutionPaths = [];

    public Wave32ErgonomicsTests()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-w32", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
    }

    [Fact]
    public async Task TypeOutlineReturnsPartialPartsAndCleanMembersRelativeBodyPathAndBoundedRange()
    {
        string dir = Path.Combine(_root, "ergo");
        Directory.CreateDirectory(Path.Combine(dir, "Lib"));
        string coreLib = typeof(object).Assembly.Location;
        await File.WriteAllTextAsync(Path.Combine(dir, "Lib", "Lib.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLib}</HintPath></Reference>
              </ItemGroup>
            </Project>
            """);

        string partA = Path.Combine(dir, "Lib", "Engine.cs");
        string partB = Path.Combine(dir, "Lib", "Engine.Extra.cs");
        string bigFile = Path.Combine(dir, "Lib", "Big.cs");
        await File.WriteAllTextAsync(partA, """
            namespace Lib;

            public sealed partial class Engine
            {
                public int Count { get; set; }
                public int Run() => Count;
            }
            """);
        await File.WriteAllTextAsync(partB, """
            namespace Lib;

            public sealed partial class Engine
            {
                internal string Tag() => "ok";
            }
            """);
        var lines = Enumerable.Range(1, 260)
            .Select(i => $"    public int M{i}() => {i}; // padding line to test default inline range budget cap");
        await File.WriteAllTextAsync(bigFile, "namespace Lib;\npublic sealed class Big\n{\n" + string.Join('\n', lines) + "\n}\n");

        string slnPath = Path.Combine(dir, "Ergo.sln");
        await File.WriteAllTextAsync(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Lib", "Lib\Lib.csproj", "{11111111-1111-1111-1111-111111111111}"
            EndProject
            Global
            	GlobalSection(SolutionConfigurationPlatforms) = preSolution
            		Debug|Any CPU = Debug|Any CPU
            	EndGlobalSection
            	GlobalSection(ProjectConfigurationPlatforms) = postSolution
            		{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            		{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
            	EndGlobalSection
            EndGlobal
            """);
        _solutionPaths.Add(slnPath);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));

        // 1. read(target="Engine", view="outline") returns both partial files + real members (NO get_Count/set_Count!).
        AgentResult outlineRes = await host.ReadAsync(new AgentRequest(Target: "Engine", View: "outline"));
        Assert.Equal("ok", outlineRes.Status);
        string outlineJson = JsonSerializer.Serialize(outlineRes.Data, ToolJson.WireOptions);
        Assert.Contains("Lib/Engine.cs", outlineJson, StringComparison.Ordinal);
        Assert.Contains("Lib/Engine.Extra.cs", outlineJson, StringComparison.Ordinal);
        Assert.Contains("\"Count\"", outlineJson, StringComparison.Ordinal);
        Assert.Contains("\"Run\"", outlineJson, StringComparison.Ordinal);
        Assert.Contains("\"Tag\"", outlineJson, StringComparison.Ordinal);
        Assert.DoesNotContain("get_Count", outlineJson, StringComparison.Ordinal);
        Assert.DoesNotContain("set_Count", outlineJson, StringComparison.Ordinal);

        // 2. read(target="Engine.Run", view="body") returns RELATIVE FilePath (not C:\...).
        AgentResult bodyRes = await host.ReadAsync(new AgentRequest(Target: "Engine.Run", View: "body"));
        Assert.Equal("ok", bodyRes.Status);
        SymbolDetail detail = Assert.IsType<SymbolDetail>(bodyRes.Data);
        Assert.False(Path.IsPathRooted(detail.FilePath), $"Expected relative path, got: {detail.FilePath}");
        Assert.Contains("Engine.cs", detail.FilePath, StringComparison.Ordinal);

        // 3. read(target="Lib/Big.cs:1-265", view="range") stays below 10 KB inline with truncated=true + nextStartLine!
        AgentResult rangeRes = await host.ReadAsync(new AgentRequest(Target: "Lib/Big.cs:1-265", View: "range"));
        Assert.Equal("ok", rangeRes.Status);
        JsonElement rangeData = JsonSerializer.SerializeToElement(rangeRes.Data, ToolJson.WireOptions);
        Assert.True(rangeData.GetProperty("truncated").GetBoolean());
        Assert.True(rangeData.GetProperty("nextStartLine").GetInt32() > 1);
        Assert.True(rangeData.GetProperty("content").GetString()!.Length <= 8500);

        // 4. Wave 4: create=true infers file-scoped namespace `Lib.Sub`, auto-imports `System.Text`,
        //    batches with editing an existing caller, and single undo deletes created file + restores caller!
        string newFile = Path.Combine(dir, "Lib", "Sub", "TextHelper.cs");
        string partABefore = await File.ReadAllTextAsync(partA);
        using (JsonDocument createBatch = JsonDocument.Parse("""
            {
              "edits": [
                {
                  "target": "Lib/Sub/TextHelper.cs",
                  "create": true,
                  "code": "public static class TextHelper\n{\n    public static string Join(string s) => new StringBuilder(s).Append('!').ToString();\n}"
                },
                {
                  "target": "Engine",
                  "position": "add_member",
                  "code": "public string Greet() => TextHelper.Join(\"hi\");"
                }
              ]
            }
            """))
        {
            AgentResult created = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: null, Mode: "apply", Arguments: createBatch.RootElement.Clone()));
            Assert.Equal("applied", created.Status);
            Assert.True(File.Exists(newFile));
            string createdText = await File.ReadAllTextAsync(newFile);
            Assert.Contains("namespace Lib.Sub;", createdText, StringComparison.Ordinal);
            Assert.Contains("using System.Text;", createdText, StringComparison.Ordinal);
            string partAAfter = await File.ReadAllTextAsync(partA);
            Assert.Contains("using Lib.Sub;", partAAfter, StringComparison.Ordinal);
            Assert.Contains("TextHelper.Join", partAAfter, StringComparison.Ordinal);

            // Reject creating over existing file without overwrite=true.
            using JsonDocument dupCreate = JsonDocument.Parse("""{"create":true,"code":"public class Dup {}"}""");
            AgentResult dupRes = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "Lib/Sub/TextHelper.cs", Mode: "apply", Arguments: dupCreate.RootElement.Clone()));
            Assert.Equal("error", dupRes.Status);

            // Single undo deletes Lib/Sub/TextHelper.cs AND restores Engine.cs!
            JsonElement createdData = JsonSerializer.SerializeToElement(created.Data, ToolJson.WireOptions);
            string undoId = createdData.GetProperty("undoId").GetString()!;
            AgentResult undoRes = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: undoId));
            Assert.Equal("undone", undoRes.Status);
            Assert.False(File.Exists(newFile));
            Assert.Equal(partABefore, await File.ReadAllTextAsync(partA));
        }
    }

    public void Dispose()
    {
        foreach (string sln in _solutionPaths)
        {
            string cachePath = DocumentIndexCache.CachePath(sln);
            try { if (File.Exists(cachePath)) File.Delete(cachePath); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
        try { if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
