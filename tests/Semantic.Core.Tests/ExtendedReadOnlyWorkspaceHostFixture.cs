#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class ExtendedReadOnlyWorkspaceHostFixture : IAsyncLifetime
{
    internal string Root { get; private set; } = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync()
    {
        (Root, Host) = await WorkspaceHostTestFixtureFactory.CreateBaseHostAsync(async root =>
        {
            string pingCalls = string.Join('\n', Enumerable.Range(0, 120).Select(i => $"    public int Call{i}() => Ping();"));
            await File.WriteAllTextAsync(Path.Combine(root, "ManyReferences.cs"),
                $"namespace Fixture;\npublic class ManyReferences\n{{\n    public int Ping() => 1;\n{pingCalls}\n}}\n");

            string budgetSource = "namespace Fixture;\n" + string.Join('\n', Enumerable.Range(0, 100)
                .Select(index => $"public sealed class BudgetType{index} {{ public int Value => {index}; }}"));
            await File.WriteAllTextAsync(Path.Combine(root, "BudgetCorpus.cs"), budgetSource);

            await File.WriteAllTextAsync(Path.Combine(root, "View.xaml"),
                "<Window><TextBlock Text=\"xaml-only-token\" /></Window>");

            await File.WriteAllTextAsync(Path.Combine(root, "TextHits.cs"), """
                namespace Fixture;
                public static class TextHits
                {
                    public static string needle = "needle";
                    public static string needles = "needles";
                    public static string One() => needle;
                    public static string Two() => needle;
                    public static string Three() => needle;
                    public static string Four() => needle;
                }
                """);

            await File.WriteAllTextAsync(Path.Combine(root, "DefaultTextLimit.cs"), """
                namespace Fixture;
                public static class DefaultTextLimit
                {
                    public static string One() => "default-token";
                    public static string Two() => "default-token";
                    public static string Three() => "default-token";
                    public static string Four() => "default-token";
                    public static string Five() => "default-token";
                    public static string Six() => "default-token";
                }
                """);

            await File.WriteAllTextAsync(Path.Combine(root, "Cycle.cs"),
                "namespace Fixture; public static class Cycle { public static int A() => B(); public static int B() => A(); }");

            string warnings = string.Join(Environment.NewLine,
                Enumerable.Range(0, 120).Select(index => $"#warning CUSTOM{index:000}"));
            await File.WriteAllTextAsync(Path.Combine(root, "ManyDiagnostics.cs"),
                $"namespace Fixture;{Environment.NewLine}{warnings}{Environment.NewLine}public static class ManyDiagnostics {{ }}");

            await File.WriteAllTextAsync(Path.Combine(root, "Commands.cs"),
                "namespace Fixture.Plugins { public abstract class BaseCommand { } public class OpenCommand : BaseCommand { } }");

            string manyCalls = string.Concat(Enumerable.Range(0, 14).Select(_ => "        Target();\n"));
            await File.WriteAllTextAsync(Path.Combine(root, "Many.cs"),
                "namespace Fixture;\npublic class Many\n{\n    public void Target() { }\n    public void Caller()\n    {\n" + manyCalls + "    }\n}\n");

            await File.WriteAllTextAsync(Path.Combine(root, "Gate.cs"), """
                namespace Fixture;
                public sealed class InlineDataAttribute : System.Attribute { public InlineDataAttribute(params object[] data) { } }
                public static class Gate { public static void Ensure(bool allowed) { } }
                public class GateTests
                {
                    [InlineData(true, false)]
                    public void Matrix(bool allowed) => Gate.Ensure(allowed);
                }
                """);

            await File.WriteAllTextAsync(Path.Combine(root, "Wild.cs"),
                "namespace Fixture; public class WildOne { }");
            await File.WriteAllTextAsync(Path.Combine(root, "Spaced.cs"),
                "namespace Fixture.Spaced; public class Alpha { } public interface IBeta { }");
            await File.WriteAllTextAsync(Path.Combine(root, "Nested.cs"),
                "namespace Outer.Inner; public class Deep { }");
            await File.WriteAllTextAsync(Path.Combine(root, "Ext.cs"), """
                namespace Fixture;
                public static class TextExtensions { public static int Twice(this string value) => value.Length * 2; }
                public class ExtUser { public int Use() => "ab".Twice(); }
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Local.cs"), """
                namespace Fixture;
                public class LocalHolder
                {
                    public int Compute()
                    {
                        var total = Twice(2);
                        return total;
                    }
                    public int Twice(int value) => value * 2;
                    public int Caller() => Compute();
                }
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Handlers.cs"), """
                namespace Fixture;
                public interface IEventHandler { }
                public abstract class HandlerBase { }
                public class ByInterface : IEventHandler { }
                public class ByBase : HandlerBase { }
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Notifier.cs"), """
                namespace Fixture;
                public interface INotifier { }
                public class HubNotifier : INotifier { }
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Lines.cs"),
                string.Join('\n', Enumerable.Range(1, 30).Select(line => $"// line {line}")));
            await File.WriteAllTextAsync(Path.Combine(root, "Lonely.cs"),
                "namespace Fixture; public class Lonely { public int Unused() => 1; }");
        });
    }

    public Task DisposeAsync()
    {
        WorkspaceHostTestFixtureFactory.DisposeHostAndTemp(Root, Host);
        return Task.CompletedTask;
    }
}

public sealed partial class WorkspaceHostExtendedReadOnlyTests(ExtendedReadOnlyWorkspaceHostFixture fixture)
    : IClassFixture<ExtendedReadOnlyWorkspaceHostFixture>
{
    private readonly WorkspaceHost _host = fixture.Host;

    private static JsonElement Arguments(string json) =>
        WorkspaceHostTestFixtureFactory.Arguments(json);

    private Task<SymbolHit> FindSymbol(string query, Func<SymbolHit, bool> predicate) =>
        WorkspaceHostTestFixtureFactory.FindSymbolAsync(_host, query, predicate);
}

#pragma warning restore CS1591
