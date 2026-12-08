namespace Semantic.Core;

/// <summary>Describes one operation exposed by the refactoring facade.</summary>
public sealed class RefactorOperationDescriptor
{
    /// <summary>Initializes an operation descriptor.</summary>
    public RefactorOperationDescriptor(
        string name,
        bool availableInPlan,
        bool availableDirectly,
        bool executableInPlan,
        IReadOnlyList<string> requiredArguments,
        IReadOnlyList<string> incompatibleStages,
        OperationMaturity maturity,
        string summary,
        bool isAgentRecommended = false)
    {
        Name = name;
        AvailableInPlan = availableInPlan;
        AvailableDirectly = availableDirectly;
        ExecutableInPlan = executableInPlan;
        RequiredArguments = requiredArguments;
        IncompatibleStages = incompatibleStages;
        Maturity = maturity;
        Summary = summary;
        IsAgentRecommended = isAgentRecommended;
    }

    /// <summary>Gets the operation name accepted by the facade.</summary>
    public string Name { get; }

    /// <summary>Gets a value indicating whether the operation is valid in a plan.</summary>
    public bool AvailableInPlan { get; }

    /// <summary>Gets a value indicating whether the direct refactor path executes it.</summary>
    public bool AvailableDirectly { get; }

    /// <summary>Gets a value indicating whether the plan executor has an implementation.</summary>
    public bool ExecutableInPlan { get; }

    /// <summary>Gets the argument names required by the direct operation.</summary>
    public IReadOnlyList<string> RequiredArguments { get; }

    /// <summary>Gets the plan stages in which the operation is not valid.</summary>
    public IReadOnlyList<string> IncompatibleStages { get; }

    /// <summary>Gets the maturity advertised to agents.</summary>
    public OperationMaturity Maturity { get; }

    /// <summary>Gets the human-readable operation summary.</summary>
    public string Summary { get; }

    /// <summary>
    /// Gets a value indicating whether the operation belongs to the twelve-operation agent catalog.
    /// Legacy and internal aliases stay dispatchable but are not advertised to agents.
    /// </summary>
    public bool IsAgentRecommended { get; }
}
