// Pass the path to an installed TypeScript compiler API (typescript.js).
const ts = require(process.argv[2]);
const path = require("node:path");
const fs = require("node:fs");
const files = fs.readdirSync(__dirname).filter(name => /\.(ts|js)$/.test(name));
const program = ts.createProgram(files.map(name => path.join(__dirname, name)), {
    allowJs: true,
    checkJs: true,
    noEmit: true,
    strict: true,
    module: ts.ModuleKind.Node16,
});
const errors = ts.getPreEmitDiagnostics(program);
if (errors.length) {
    throw new Error(errors.map(d => ts.flattenDiagnosticMessageText(d.messageText, "\n")).join("\n"));
}
const checker = program.getTypeChecker();
function location(node) {
    const source = node.getSourceFile();
    const { line } = source.getLineAndCharacterOfPosition(node.getStart());
    return `${path.basename(source.fileName)}:${line + 1}`;
}
const edges = [];
for (const name of files) {
    const visit = node => {
        if (ts.isCallExpression(node)) {
            const declaration = checker.getResolvedSignature(node)?.getDeclaration();
            if (!declaration) throw new Error(`Unresolved signature at ${location(node)}`);
            // Overload signatures share the runtime function targeted by the call graph.
            const implementation = ts.isFunctionDeclaration(declaration) && !declaration.body && declaration.name
                ? checker.getSymbolAtLocation(declaration.name)?.declarations?.find(d => ts.isFunctionDeclaration(d) && d.body)
                : undefined;
            edges.push(`${location(node)} ${location(implementation ?? declaration)}`);
        }
        ts.forEachChild(node, visit);
    };
    visit(program.getSourceFile(path.join(__dirname, name)));
}
console.log(edges.sort().join("\n"));
