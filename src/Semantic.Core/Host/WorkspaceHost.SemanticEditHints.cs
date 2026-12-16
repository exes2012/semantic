namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static (string Updated, string? Error) ApplyLineRangeEdit(
        SourceText source, int startLine, int endLine, string position, string code, string lineEnding)
    {
        int total = source.Lines.Count;
        if (startLine < 1 || startLine > total)
            return ("", $"Start line {startLine} is out of range (1..{total}).");
        int clampedEnd = Math.Clamp(endLine, startLine, total);
        int startLineIdx = startLine - 1;
        int endLineIdx = clampedEnd - 1;

        switch (position)
        {
            case "replace":
                return ApplyLineRangeReplace(source, startLine, clampedEnd, code, lineEnding);

            case "insert_after" or "after":
                {
                    string indent = LineIndentAt(source, source.Lines[startLineIdx].Start);
                    string formattedBlock = ReindentBlock(code, indent, lineEnding);
                    int insertPos = source.Lines[endLineIdx].EndIncludingLineBreak;
                    string full = source.ToString();
                    string leadingBreak = insertPos == full.Length && !full.EndsWith('\n') ? lineEnding : string.Empty;
                    string insertion = leadingBreak + lineEnding + formattedBlock + lineEnding;
                    return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
                }

            case "insert_before" or "before":
                {
                    string indent = LineIndentAt(source, source.Lines[startLineIdx].Start);
                    string formattedBlock = ReindentBlock(code, indent, lineEnding);
                    int insertPos = source.Lines[startLineIdx].Start;
                    string full = source.ToString();
                    string insertion = formattedBlock + lineEnding + lineEnding;
                    return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
                }

            case "add_member" or "append_member" or "append":
                return ApplyLineRangeAddMember(source, startLineIdx, endLineIdx, code, lineEnding);

            default:
                return ("", $"Unsupported edit position '{position}'. Use: replace, add_member, insert_before, insert_after.");
        }
    }

    private static (string Updated, string? Error) ApplyLineRangeAddMember(
        SourceText source, int startLineIdx, int endLineIdx, string code, string lineEnding)
    {
        int closeLineIdx = -1;
        for (int idx = endLineIdx; idx >= startLineIdx; idx--)
        {
            if (source.Lines[idx].ToString().Contains('}', StringComparison.Ordinal))
            {
                closeLineIdx = idx;
                break;
            }
        }
        if (closeLineIdx < 0)
            return ("", $"Target line range {startLineIdx + 1}-{endLineIdx + 1} does not contain a closing brace for position='add_member'.");

        string full = source.ToString();
        string baseIndent = LineIndentAt(source, source.Lines[startLineIdx].Start);
        string memberIndent = baseIndent + "    ";
        string formattedBlock = ReindentBlock(code, memberIndent, lineEnding);

        TextLine closeLine = source.Lines[closeLineIdx];
        string closeText = closeLine.ToString();
        int braceCol = closeText.LastIndexOf('}');
        if (!string.IsNullOrWhiteSpace(closeText[..braceCol]))
        {
            int insertPos = closeLine.Start + braceCol;
            string insertion = lineEnding + formattedBlock + lineEnding + baseIndent;
            return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
        }

        int lineInsertPos = closeLine.Start;
        bool hasContentAbove = closeLineIdx > startLineIdx && !PrecededByBlankLine(source, closeLineIdx);
        string prefix = hasContentAbove ? lineEnding : string.Empty;
        string blockInsertion = prefix + formattedBlock + lineEnding;
        return (string.Concat(full.AsSpan(0, lineInsertPos), blockInsertion, full.AsSpan(lineInsertPos)), null);
    }

    private static string BuildOldTextMissError(
        SourceText source,
        string relFile,
        SyntaxNode? root,
        SyntaxNode? scopeNode,
        int? startLine,
        string scopeSlice,
        int spanStart,
        string oldText,
        int? lineHint)
    {
        int baseLine1 = source.Lines.GetLineFromPosition(spanStart).LineNumber + 1;
        int? fuzzyLine = FindBestFuzzyMatchLine(scopeSlice, baseLine1, oldText);
        int? anchorLine = fuzzyLine
            ?? lineHint
            ?? (scopeNode is not null
                ? source.Lines.GetLineFromPosition(scopeNode.SpanStart).LineNumber + 1
                : startLine);

        string? nearestSym = anchorLine is int ln && root is not null
            ? FindNearestEnclosingSymbolName(root, source, ln)
            : null;
        if (nearestSym is null && (startLine.HasValue || scopeNode is not null) && scopeNode is not null)
        {
            SyntaxNode decl = PromoteToMemberDeclaration(scopeNode);
            if (decl is MemberDeclarationSyntax member)
                nearestSym = FormatQualifiedMemberName(member);
        }

        string symToken = string.IsNullOrWhiteSpace(nearestSym) ? "<symbol>" : nearestSym;
        return $"arguments.oldText was not found inside the target scope.\nTip: if you are replacing a whole symbol, use target=\"{relFile}::{symToken}\", position=\"replace\", code=... (no oldText needed).";
    }

    private static string? FindNearestEnclosingSymbolName(SyntaxNode root, SourceText source, int line1Based)
    {
        int targetLineIdx = Math.Clamp(line1Based - 1, 0, Math.Max(0, source.Lines.Count - 1));
        MemberDeclarationSyntax? candidate = root
            .DescendantNodes()
            .OfType<MemberDeclarationSyntax>()
            .Where(m => m is not BaseNamespaceDeclarationSyntax)
            .Select(m => (Member: m, Span: m.GetLocation().GetLineSpan()))
            .Where(x => x.Span.StartLinePosition.Line <= targetLineIdx && targetLineIdx <= x.Span.EndLinePosition.Line)
            .OrderBy(x => x.Member.Span.Length)
            .Select(x => x.Member)
            .FirstOrDefault();

        if (candidate is null)
            return null;

        return FormatQualifiedMemberName(candidate);
    }

    private static string? FormatQualifiedMemberName(MemberDeclarationSyntax member)
    {
        string? name = GetMemberName(member);
        if (string.IsNullOrWhiteSpace(name))
            return null;

        if (member is BaseTypeDeclarationSyntax)
        {
            BaseTypeDeclarationSyntax? outer = member.Ancestors().OfType<BaseTypeDeclarationSyntax>().FirstOrDefault();
            return outer is not null ? $"{outer.Identifier.ValueText}.{name}" : name;
        }

        BaseTypeDeclarationSyntax? parentType = member.Ancestors().OfType<BaseTypeDeclarationSyntax>().FirstOrDefault();
        return parentType is not null ? $"{parentType.Identifier.ValueText}.{name}" : name;
    }

    private static int? FindBestFuzzyMatchLine(string scopeSlice, int baseLine1Based, string oldText)
    {
        string? anchor = oldText
            .Split('\n')
            .Select(l => l.Trim())
            .Where(l => l.Length >= 4)
            .OrderByDescending(l => l.Length)
            .FirstOrDefault()
            ?? oldText.Split('\n').Select(l => l.Trim()).FirstOrDefault(l => l.Length > 0);
        if (anchor is null)
            return null;

        List<string> anchorTokens = ExtractFuzzyTokens(anchor);
        if (anchorTokens.Count == 0)
            return null;

        int bestIdx = -1;
        int bestScore = 0;
        string[] lines = scopeSlice.Split('\n');
        for (int i = 0; i < lines.Length; i++)
        {
            string trimmed = lines[i].Trim();
            if (trimmed.Length == 0) continue;
            List<string> lineTokens = ExtractFuzzyTokens(trimmed);
            if (lineTokens.Count == 0) continue;

            int overlap = 0;
            foreach (string token in anchorTokens)
            {
                if (lineTokens.Contains(token, StringComparer.Ordinal))
                    overlap++;
            }
            int score = overlap * 100 / Math.Max(anchorTokens.Count, 1);
            if (score > bestScore && overlap >= 1)
            {
                bestScore = score;
                bestIdx = i;
            }
        }

        return bestIdx >= 0 && bestScore >= 35 ? baseLine1Based + bestIdx : null;
    }

    private static List<string> ExtractFuzzyTokens(string text)
    {
        var tokens = new List<string>();
        int start = -1;
        for (int i = 0; i < text.Length; i++)
        {
            char c = text[i];
            if (char.IsLetterOrDigit(c) || c == '_')
            {
                if (start < 0) start = i;
            }
            else if (start >= 0)
            {
                tokens.Add(text[start..i].ToLowerInvariant());
                start = -1;
            }
        }
        if (start >= 0)
            tokens.Add(text[start..].ToLowerInvariant());
        return tokens;
    }
}
