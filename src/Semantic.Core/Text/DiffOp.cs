namespace Semantic.Core.Text;

internal enum DiffKind
{
    Equal,
    Delete,
    Insert,
}

/// <summary>One element of an edit script between two line sequences.</summary>
internal readonly record struct DiffOp(DiffKind Kind, string Line);
