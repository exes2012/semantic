#pragma warning disable CA1707, CS1591 // Test fixtures are executable contracts, not public library API.
using Semantic.Core.Operations;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.Text;
using Xunit;

namespace Semantic.Core.Tests;

/// <summary>
/// Contract tests for the modern C# skeleton generator: primary constructors, attributes,
/// partial-type merging, the generated-code guard, and the hand-written regression/budget path.
/// All fixtures are in-memory Roslyn compilations; no MSBuild load or restore is involved.
/// </summary>
public sealed class SkeletonGeneratorModernCSharpTests
{
    private static readonly MetadataReference[] _references =
    [
        MetadataReference.CreateFromFile(typeof(object).Assembly.Location),
        MetadataReference.CreateFromFile(typeof(Enumerable).Assembly.Location),
    ];

    [Fact]
    public async Task PrimaryConstructorParametersSurviveForClassAndRecord()
    {
        const string code = """
            namespace Modern;

            public interface IOrderService { }

            public abstract class ControllerBase { }

            public sealed class OrderController(IOrderService service) : ControllerBase
            {
                public IOrderService Service { get; } = service;
            }

            public sealed record OrderLine(int Sku, int Quantity);
            """;

        using var workspace = new AdhocWorkspace();
        Solution solution = CreateSolution(workspace, ("Modern.cs", @"C:\Test\Modern.cs", code));
        Project project = solution.Projects.Single();
        Document document = project.Documents.Single();

        string fileSkeleton = await SkeletonGenerator.GenerateSkeletonAsync(document);
        Assert.Contains("public sealed class OrderController(IOrderService service) : ControllerBase",
            fileSkeleton, StringComparison.Ordinal);
        Assert.Contains("public sealed record OrderLine(int Sku, int Quantity)",
            fileSkeleton, StringComparison.Ordinal);

        INamedTypeSymbol controller = Assert.IsAssignableFrom<INamedTypeSymbol>(
            (await project.GetCompilationAsync())!.GetTypeByMetadataName("Modern.OrderController"));
        string typeSkeleton = await SkeletonGenerator.GenerateTypeSkeletonAsync(controller);
        Assert.Contains("public sealed class OrderController(IOrderService service) : ControllerBase",
            typeSkeleton, StringComparison.Ordinal);
    }

    [Fact]
    public async Task AttributesOnTypesAndMembersArePreservedCompactly()
    {
        const string code = """
            using System;

            namespace Modern;

            public sealed class HttpPostAttribute : Attribute
            {
                public HttpPostAttribute(string route) { }
            }

            public sealed class ObservablePropertyAttribute : Attribute { }

            public sealed class RouteAttribute : Attribute
            {
                public RouteAttribute(string template) { }
            }

            [Route("api/orders")]
            public sealed class OrdersController
            {
                [ObservableProperty]
                private int _count;

                [HttpPost("submit")]
                public void Submit(int id) => _count = id;
            }
            """;

        using var workspace = new AdhocWorkspace();
        Solution solution = CreateSolution(workspace, ("Orders.cs", @"C:\Test\Orders.cs", code));
        string skeleton = await SkeletonGenerator.GenerateSkeletonAsync(solution.Projects.Single().Documents.Single());

        Assert.Contains("[Route(\"api/orders\")]", skeleton, StringComparison.Ordinal);
        Assert.Contains("[HttpPost(\"submit\")]", skeleton, StringComparison.Ordinal);
        Assert.Contains("[ObservableProperty]", skeleton, StringComparison.Ordinal);
        // Compact single-line form: every bracketed attribute must fit on one skeleton line.
        Assert.Equal("[HttpPost(\"submit\")]",
            skeleton.Split('\n').Single(line => line.Contains("[HttpPost(", StringComparison.Ordinal)).Trim());
        Assert.Equal("[ObservableProperty]",
            skeleton.Split('\n').Single(line => line.Contains("[ObservableProperty]", StringComparison.Ordinal)).Trim());
    }

    [Fact]
    public async Task PartialTypeAcrossDocumentsMergesWithoutDuplicateMembersOrAttributes()
    {
        const string first = """
            using System;

            namespace Modern;

            [AttributeUsage(AttributeTargets.Class, AllowMultiple = true)]
            public sealed class TagAttribute : Attribute
            {
                public TagAttribute(string value) { }
            }

            [Tag("same")]
            public partial class Widget
            {
                public int Shared { get; set; }

                public void FromFirst() { }
            }
            """;

        const string second = """
            namespace Modern;

            [Tag("same")]
            public partial class Widget
            {
                public void FromSecond() { }
            }
            """;

        using var workspace = new AdhocWorkspace();
        Solution solution = CreateSolution(workspace,
            ("Widget.cs", @"C:\Test\Widget.cs", first),
            ("Widget.Partial.cs", @"C:\Test\Widget.Partial.cs", second));
        Compilation compilation = (await solution.Projects.Single().GetCompilationAsync())!;

        INamedTypeSymbol widget = Assert.IsAssignableFrom<INamedTypeSymbol>(
            compilation.GetTypeByMetadataName("Modern.Widget"));
        string skeleton = await SkeletonGenerator.GenerateTypeSkeletonAsync(widget);

        Assert.Equal(1, CountOccurrences(skeleton, "[Tag(\"same\")]"));
        Assert.Equal(1, CountOccurrences(skeleton, "partial class Widget"));
        Assert.Equal(1, CountOccurrences(skeleton, "FromFirst"));
        Assert.Equal(1, CountOccurrences(skeleton, "FromSecond"));
        Assert.Equal(1, CountOccurrences(skeleton, "Shared"));
        Assert.Contains("FromFirst", skeleton, StringComparison.Ordinal);
        Assert.Contains("FromSecond", skeleton, StringComparison.Ordinal);
    }

    [Fact]
    public async Task GeneratedDocumentsCollapseToSingleLineHeader()
    {
        const string body = """
            namespace Modern;

            public partial class Widget
            {
                public int Value { get; set; }

                public void Compute()
                {
                    Value = 41 + 1;
                }
            }
            """;

        using var workspace = new AdhocWorkspace();
        Solution solution = CreateSolution(workspace,
            ("Widget.g.cs", @"C:\Test\Widget.g.cs", body),
            ("Model.cs", @"C:\Test\Model.cs", "// <auto-generated />\n" + body),
            ("Snapshot.cs", @"C:\Test\Snapshot.cs", "// [GeneratedCode(\"Tool\", \"1.0\")]\n" + body));

        foreach (Document document in solution.Projects.Single().Documents)
        {
            string skeleton = await SkeletonGenerator.GenerateSkeletonAsync(document);
            string line = Assert.Single(NonEmptyLines(skeleton));
            Assert.Contains("[generated]", line, StringComparison.Ordinal);
            Assert.Contains(document.Name, line, StringComparison.Ordinal);
            Assert.Contains("lines", line, StringComparison.Ordinal);
            Assert.DoesNotContain("class Widget", skeleton, StringComparison.Ordinal);
            Assert.DoesNotContain("Compute", skeleton, StringComparison.Ordinal);
        }

        Compilation compilation = (await solution.Projects.Single().GetCompilationAsync())!;
        INamedTypeSymbol generatedWidget = Assert.IsAssignableFrom<INamedTypeSymbol>(
            compilation.GetTypeByMetadataName("Modern.Widget"));
        string typeSkeleton = await SkeletonGenerator.GenerateTypeSkeletonAsync(generatedWidget);
        string generatedLine = Assert.Single(NonEmptyLines(typeSkeleton));
        Assert.Contains("[generated]", generatedLine, StringComparison.Ordinal);
        Assert.DoesNotContain("class Widget", typeSkeleton, StringComparison.Ordinal);
    }

    [Fact]
    public async Task HandWrittenSkeletonKeepsSignaturesSuppressesBodiesAndHonoursBudget()
    {
        const string code = """
            namespace Modern;

            public sealed class Calculator
            {
                private readonly int _seed = 42;

                public int Add(int a, int b)
                {
                    var internalMarker = a + b + _seed;
                    return internalMarker;
                }
            }
            """;

        using var workspace = new AdhocWorkspace();
        Solution solution = CreateSolution(workspace, ("Calculator.cs", @"C:\Test\Calculator.cs", code));
        Document document = solution.Projects.Single().Documents.Single();

        string skeleton = await SkeletonGenerator.GenerateSkeletonAsync(document);
        Assert.Contains("public int Add(int a, int b);", skeleton, StringComparison.Ordinal);
        Assert.Contains("private readonly int _seed;", skeleton, StringComparison.Ordinal);
        Assert.DoesNotContain("internalMarker", skeleton, StringComparison.Ordinal);
        Assert.DoesNotContain("return", skeleton, StringComparison.Ordinal);

        string budgeted = await SkeletonGenerator.GenerateSkeletonAsync(document, maxChars: 120);
        Assert.True(budgeted.Length <= 120, $"Budgeted skeleton was {budgeted.Length} characters.");
        Assert.Contains("//", budgeted, StringComparison.Ordinal);
    }

    private static Solution CreateSolution(AdhocWorkspace workspace,
        params (string Name, string FilePath, string Code)[] documents)
    {
        var projectId = ProjectId.CreateNewId();
        Solution solution = workspace.CurrentSolution
            .AddProject(projectId, "Modern", "Modern", LanguageNames.CSharp)
            .WithProjectMetadataReferences(projectId, _references)
            .WithProjectCompilationOptions(projectId,
                new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary))
            .WithProjectParseOptions(projectId, new CSharpParseOptions(LanguageVersion.Latest));
        foreach ((string name, string filePath, string code) in documents)
        {
            solution = solution.AddDocument(DocumentId.CreateNewId(projectId), name,
                SourceText.From(code), filePath: filePath);
        }

        return solution;
    }

    private static string[] NonEmptyLines(string value) => value
        .Split('\n', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)
        .Where(line => line.Length > 0)
        .ToArray();

    private static int CountOccurrences(string value, string needle) =>
        value.Split(needle, StringSplitOptions.None).Length - 1;
}
