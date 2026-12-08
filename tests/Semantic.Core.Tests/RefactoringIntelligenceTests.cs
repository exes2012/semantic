#pragma warning disable CA1707, CS1591, IDE0005, IDE0055
using Semantic.Core.Operations;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.Text;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class RefactoringIntelligenceTests
{
    [Fact]
    public async Task SkeletonGenerator_ProducesTokenEfficientClassOutlineWithLineCounts()
    {
        using var workspace = new AdhocWorkspace();
        var projectId = ProjectId.CreateNewId();
        var docId = DocumentId.CreateNewId(projectId);

        const string code = """
            namespace Demo.Web.Controllers;

            public class OrderController : BaseController
            {
                private readonly IDbContext _db;
                private readonly ILogger _logger;

                public string ControllerName { get; set; }

                public async Task<int> CalculateOrder(int id)
                {
                    var order = await _db.Orders.FindAsync(id);
                    return order.Total;
                }

                public void PureHelper(string str)
                {
                    System.Console.WriteLine(str);
                }
            }
            """;

        PortableExecutableReference mscorlib = MetadataReference.CreateFromFile(typeof(object).Assembly.Location);
        Solution solution = workspace.CurrentSolution
            .AddProject(projectId, "Demo.Web", "Demo.Web", LanguageNames.CSharp)
            .WithProjectMetadataReferences(projectId, [mscorlib])
            .AddDocument(docId, "OrderController.cs", SourceText.From(code), filePath: @"C:\Test\OrderController.cs");

        Document doc = solution.GetDocument(docId)!;
        string skeleton = await SkeletonGenerator.GenerateSkeletonAsync(doc);

        Assert.NotNull(skeleton);
        Assert.Contains("public class OrderController : BaseController", skeleton, StringComparison.Ordinal);
        Assert.Contains("private readonly IDbContext _db;", skeleton, StringComparison.Ordinal);
        Assert.Contains("private readonly ILogger _logger;", skeleton, StringComparison.Ordinal);
        Assert.Contains("public string ControllerName { get; set; }", skeleton, StringComparison.Ordinal);
        Assert.Contains("CalculateOrder(int id);", skeleton, StringComparison.Ordinal);
        Assert.Contains("PureHelper(string str);", skeleton, StringComparison.Ordinal);
        Assert.DoesNotContain("FindAsync", skeleton, StringComparison.Ordinal);
    }
}
