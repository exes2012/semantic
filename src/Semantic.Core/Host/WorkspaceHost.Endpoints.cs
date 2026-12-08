namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>"GET /api/v1/Qa/families/{id:guid}" for an ASP.NET controller action, else null. A caller chain
    /// ends at an action, and the question behind it is usually "which endpoint": Haiku bench h4 read three
    /// files to assemble the route from the class and method attributes.</summary>
    private static string? HttpEndpoint(ISymbol symbol)
    {
        if (symbol is not IMethodSymbol method || method.ContainingType is not { } type) return null;
        (string? verb, string? template) = ActionAttributes(method);
        if (verb is null && template is null) return null;
        string route = template is not null && (template.StartsWith('/') || template.StartsWith("~/", StringComparison.Ordinal))
            ? template.TrimStart('~', '/')
            : string.Join('/', new[] { ClassRoute(type), template }.Where(part => !string.IsNullOrEmpty(part)).Select(part => part!.Trim('/')));
        string controller = type.Name.EndsWith("Controller", StringComparison.Ordinal) ? type.Name[..^"Controller".Length] : type.Name;
        route = route.Replace("[controller]", controller, StringComparison.OrdinalIgnoreCase)
            .Replace("[action]", method.Name, StringComparison.OrdinalIgnoreCase);
        return $"{verb ?? "ANY"} /{route}";
    }

    /// <summary>The HTTP verb of [HttpGet]/[HttpPost]... and the action's own route template.</summary>
    private static (string? Verb, string? Template) ActionAttributes(IMethodSymbol method)
    {
        string? verb = null, template = null;
        foreach (AttributeData attribute in method.GetAttributes())
        {
            string name = attribute.AttributeClass?.Name ?? string.Empty;
            if (name == "RouteAttribute") template ??= AttributeTemplate(attribute);
            else if (name.Length > "HttpAttribute".Length && name.StartsWith("Http", StringComparison.Ordinal) &&
                name.EndsWith("Attribute", StringComparison.Ordinal))
            {
                verb ??= name["Http".Length..^"Attribute".Length].ToUpperInvariant();
                template ??= AttributeTemplate(attribute);
            }
        }
        return (verb, template);
    }

    private static string? ClassRoute(INamedTypeSymbol? type)
    {
        for (; type is not null; type = type.BaseType)
            foreach (AttributeData attribute in type.GetAttributes())
                if (attribute.AttributeClass?.Name == "RouteAttribute" && AttributeTemplate(attribute) is string route)
                    return route;
        return null;
    }

    /// <summary>The first string argument; read from syntax when the constructor did not bind (partial loads).</summary>
    private static string? AttributeTemplate(AttributeData attribute)
    {
        // A params/array argument ([InlineData(1, 2)]) throws on Value: Haiku bench h7w q5 lost callers to it.
        if (attribute.ConstructorArguments.Length > 0)
        {
            TypedConstant constant = attribute.ConstructorArguments[0];
            if (constant.Kind == TypedConstantKind.Array) return null;
            if (constant.Value is string bound) return bound;
        }
        return attribute.ApplicationSyntaxReference?.GetSyntax() is AttributeSyntax { ArgumentList.Arguments: [var first, ..] } &&
            first.Expression is LiteralExpressionSyntax literal && literal.Token.Value is string text ? text : null;
    }
}
