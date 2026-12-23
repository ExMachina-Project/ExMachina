/** 静态解析实际词典的具名导入/对象展开；不执行应用代码，不混入同文件另一语言。 */
import { readFileSync, statSync } from "node:fs";
import { dirname, resolve, sep } from "node:path";
import ts from "typescript";

export function dictionaryKeys(entry, name, root = dirname(entry)) {
  const allowed = resolve(root); const loaded = new Map(); const visiting = new Set();
  const inside = (file) => file.startsWith(`${allowed}${sep}`);
  function module(file) {
    file = resolve(file);
    if (!inside(file)) throw new Error(`词典导入越界：${file}`);
    if (loaded.has(file)) return loaded.get(file);
    if (loaded.size >= 64 || statSync(file).size > 1024 * 1024) throw new Error("词典源码数量或大小超限");
    const source = ts.createSourceFile(file, readFileSync(file, "utf8"), ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
    if (source.parseDiagnostics.length) throw new Error(`词典源码解析失败：${file}`);
    const bindings = new Map(); const imports = new Map();
    for (const statement of source.statements) {
      if (ts.isVariableStatement(statement)) for (const declaration of statement.declarationList.declarations) {
        if (ts.isIdentifier(declaration.name) && declaration.initializer) bindings.set(declaration.name.text, declaration.initializer);
      }
      if (!ts.isImportDeclaration(statement) || statement.importClause?.isTypeOnly) continue;
      const named = statement.importClause?.namedBindings;
      if (!named || !ts.isNamedImports(named) || !ts.isStringLiteral(statement.moduleSpecifier)) continue;
      const path = statement.moduleSpecifier.text;
      for (const imported of named.elements) {
        if (imported.isTypeOnly) continue;
        imports.set(imported.name.text, { path, name: (imported.propertyName ?? imported.name).text });
      }
    }
    const value = { file, bindings, imports }; loaded.set(file, value); return value;
  }
  function binding(owner, key) {
    const identity = `${owner.file}:${key}`;
    if (visiting.has(identity) || visiting.size >= 32) throw new Error(`词典循环/深度超限：${identity}`);
    visiting.add(identity);
    try {
      const expression = owner.bindings.get(key);
      if (expression) return object(owner, expression);
      const imported = owner.imports.get(key);
      if (!imported || !imported.path.startsWith(".")) throw new Error(`词典展开来源无法静态核验：${identity}`);
      const target = resolve(dirname(owner.file), imported.path.endsWith(".ts") ? imported.path : `${imported.path}.ts`);
      return binding(module(target), imported.name);
    } finally { visiting.delete(identity); }
  }
  function object(owner, expression) {
    while (ts.isAsExpression(expression) || ts.isTypeAssertionExpression(expression)
      || ts.isSatisfiesExpression(expression) || ts.isParenthesizedExpression(expression)) expression = expression.expression;
    if (ts.isIdentifier(expression)) return binding(owner, expression.text);
    if (!ts.isObjectLiteralExpression(expression)) throw new Error(`词典不是可核验的静态对象：${owner.file}`);
    const keys = new Set();
    for (const property of expression.properties) {
      if (ts.isSpreadAssignment(property)) {
        for (const key of object(owner, property.expression)) keys.add(key);
        continue;
      }
      if (!ts.isPropertyAssignment(property) || !(ts.isStringLiteral(property.name) || ts.isIdentifier(property.name))
        || !(ts.isStringLiteral(property.initializer) || ts.isNoSubstitutionTemplateLiteral(property.initializer))) {
        throw new Error(`词典含动态或非字符串词条：${owner.file}`);
      }
      keys.add(property.name.text);
    }
    return keys;
  }
  return binding(module(entry), name);
}
