namespace Semantic.Core;

/// <summary>Registry of high-leverage semantic refactoring operations exposed by the v2 daemon.</summary>
public static class RefactorOperations
{
    private static readonly IReadOnlyList<RefactorOperationDescriptor> _allOperations =
    [
        new("edit", false, true, false, [], [], OperationMaturity.Stable,
            "Surgical symbol/range semantic edit (replace, add_member, insert_before, insert_after, oldText patch) with auto-import and compile verification.", true),
        new("rename", true, true, true, ["newName"], [], OperationMaturity.Stable,
            "Semantic rename across the solution (optionally renaming matching type files).", true),
        new("change_signature", false, true, false, ["declaration"], [], OperationMaturity.Stable,
            "Changes a method signature and rewrites every supported call site.", true),
        new("safe_delete", false, true, false, [], [], OperationMaturity.Stable,
            "Deletes a symbol after verifying zero live references remain.", true),
        new("delete_file", false, true, false, [], [], OperationMaturity.Stable,
            "Deletes a source file after verifying zero external references (or force=true) and removing explicit .csproj Compile entries.", true),
        new("auto_import", false, true, false, [], [], OperationMaturity.Stable,
            "Adds unambiguous missing using directives for unresolved types in a document.", true),
        new("code_action", false, true, false, [], [], OperationMaturity.Stable,
            "Lists or applies Roslyn analyzer code actions on a document.", true),
    ];

    /// <summary>Gets the high-leverage operations advertised to agents.</summary>
    public static IReadOnlyList<RefactorOperationDescriptor> AgentCatalog => _allOperations;

    /// <summary>Gets the full operation registry.</summary>
    public static IReadOnlyList<RefactorOperationDescriptor> Registry => _allOperations;

    /// <summary>Finds an operation by name using case-insensitive comparison.</summary>
    /// <param name="name">Operation name.</param>
    public static RefactorOperationDescriptor? Find(string name) => _allOperations.FirstOrDefault(
        item => string.Equals(item.Name, name, StringComparison.OrdinalIgnoreCase));
}
