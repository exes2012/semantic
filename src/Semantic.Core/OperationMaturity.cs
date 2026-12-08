namespace Semantic.Core;

/// <summary>Describes how confidently an operation can be advertised to an agent.</summary>
public enum OperationMaturity
{
    /// <summary>The operation is supported by the current execution path.</summary>
    Stable,

    /// <summary>The operation is supported but requires additional review.</summary>
    Experimental,

    /// <summary>The operation is understood but is not executable in this build.</summary>
    Planned,
}
