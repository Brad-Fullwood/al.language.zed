// Run with Node and Ajv 8: node --test crates/al-test-harness/tests/project_schemas.cjs
// Exercise the draft-07 schema Zed associates with app.json. The native writer
// and the compiler comparison use the same manifest cases.
const assert = require("node:assert/strict")
const test = require("node:test")
const Ajv = require("ajv")
const schema = require("../../../schemas/app.json")
const cases = require("../../al-emit/tests/fixtures/manifest_cases.json")

const validate = new Ajv({ allErrors: true, strict: false }).compile(schema)
const base = {
    id: "10000000-1111-2222-3333-123456789abc",
    name: "Test App",
    publisher: "Test Publisher",
    version: "1.0.0.0",
    runtime: "15.0",
    target: "Cloud",
    idRanges: [{ from: 50100, to: 50199 }],
    dependencies: [],
}

test("the editor agrees with the compiler on manifest structure", () => {
    // Draft 7 checks the authored types. The compiler coerces scalars,
    // checks runtime compatibility and compares values across the manifest.
    const compilerOnly = new Set([
        "boolean as text", "numbers in text fields", "range bounds as text",
        "alternate IDs on an old runtime", "runtime that was not released",
        "exposure policy on an old runtime", "warning suppression on an old runtime",
        "range is reversed", "ranges overlap", "dependency on itself",
        "dependency repeated in other notation", "locale twice",
    ])
    const wrong = []
    for (const { name, set, unset = [], code } of cases) {
        if (compilerOnly.delete(name)) continue
        const manifest = { ...base, ...set }
        for (const field of unset) delete manifest[field]
        if (validate(manifest) !== !code) wrong.push([name, validate.errors || code])
    }
    assert.deepEqual([...compilerOnly], [], "named compiler cases must still exist")
    assert.deepEqual(wrong, [])
})

test("each dependency or friend names its app, including the legacy spelling", () => {
    const id = "20000000-1111-2222-3333-123456789abc"
    for (const key of ["dependencies", "internalsVisibleTo"]) {
        const dep = { name: "Example", publisher: "Test" }
        if (key === "dependencies") dep.version = "1.0.0.0"
        assert.equal(validate({ ...base, [key]: [dep] }), false, key)
        for (const field of ["appId", "id"]) {
            assert.equal(validate({ ...base, [key]: [{ ...dep, [field]: id }] }), true, key)
            assert.equal(validate({ ...base, [key]: [{ ...dep, [field]: "broken" }] }), false, key)
        }
    }
})

test("architecture rule values agree with arch-lint", () => {
    const schema = require("../../../schemas/alarch.json")
    const validate = new Ajv({ allErrors: true, strict: false }).compile(schema)
    const cases = require("./cli_smoke/arch_rules.json")
    const wrong = cases.filter(({ valid, rule }) => validate({ rules: [rule] }) !== valid)
    assert.deepEqual(wrong.map(({ rule }) => rule.description), [])
})

for (const [adapter, schema] of [
    ["al", require("../../../debug_adapter_schemas/al.json")],
    ["al-debugger", require("../../../extensions/al-debugger/debug_adapter_schemas/al-debugger.json")],
]) {
    const validate = new Ajv({ strict: false }).compile(schema)
    const attach = { adapter, label: "Debug", request: "attach" }
    const capture = { ...attach, snapshot: "capture" }

    test(`${adapter} capture requires a recordable client`, () => {
        for (const breakOnNext of ["WebClient", "WebServiceClient", "Background", "ClientService"]) {
            assert.equal(validate({ ...capture, breakOnNext }), true, breakOnNext)
        }
        const invalid = [capture, ...["Agent", "Unknown", "", null, 1].map(
            breakOnNext => ({ ...capture, breakOnNext }),
        )]
        assert.deepEqual(invalid.filter(config => validate(config)), [])
    })

    test(`${adapter} keeps ordinary attach and replay separate from capture`, () => {
        assert.equal(validate(attach), true)
        assert.equal(validate({ ...attach, breakOnNext: "Agent" }), true)
        assert.equal(validate({ ...attach, request: "launch", snapshotFileName: "a.zip" }), true)
        assert.equal(validate({ ...attach, snapshotFileName: "a.zip" }), false)
        assert.equal(validate({ ...capture, request: "launch", breakOnNext: "WebClient" }), false)
    })
}
