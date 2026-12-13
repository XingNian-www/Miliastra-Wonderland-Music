import test from 'node:test'
import assert from 'node:assert/strict'
import fixture from '../mock/fixtures.config.js'
import {
  HIDDEN_SECTIONS,
  normalizeSection,
  projectConfigSections,
  rebuildSectionDefaults,
  sectionFieldCount,
} from './configSchema.js'

test('generic navigation and field lookup omit visual ownership without mutating the schema', () => {
  const sections = projectConfigSections(fixture.sections)
  const names = sections.map(({ name }) => name)
  for (const name of ['visual', 'screen', 'stability', 'templates', 'moderation', ...HIDDEN_SECTIONS]) {
    assert.ok(!names.includes(name), `${name} should not be in generic navigation`)
  }
  for (const name of ['window', 'ocr', 'startup', 'output', 'invite']) {
    const fullSection = fixture.sections.find((section) => section.name === name)
    const genericSection = sections.find((section) => section.name === name)
    const genericPaths = genericSection.fields.map((field) => field.path)
    const visual = fullSection.fields.filter((field) => field.managedBy === 'visual')
    assert.ok(visual.length > 0)
    assert.equal(sectionFieldCount(genericSection), fullSection.fields.length - visual.length)
    for (const field of visual) assert.ok(!genericPaths.includes(field.path), field.path)
  }
})

test('untagged legacy fields are still shown, regardless of section name or aggregate count', () => {
  const legacy = { name: 'visual', visualFields: 1, fields: [{ path: 'visual.name' }] }
  const unowned = { name: 'window', fields: [{ path: 'window.title', managedBy: null }] }
  assert.deepEqual(projectConfigSections([legacy, unowned]), [legacy, unowned])
})

test('reset and normalization submit the full mixed section without changing visual values', () => {
  const section = {
    name: 'mixed',
    fields: [
      { path: 'mixed.nested.visual', managedBy: 'visual', kind: { type: 'stringArray' }, default: ['default'] },
      { path: 'mixed.nested.generic', kind: { type: 'int' }, default: 10 },
      { path: 'mixed.visual', managedBy: 'visual', kind: { type: 'rect' }, default: { x: 0, y: 0, width: 1, height: 1 } },
      { path: 'mixed.bootstrap', source: 'bootstrap', default: 'bootstrap-ignored' },
    ],
  }
  const [genericSection] = projectConfigSections([section])
  const draft = {
    nested: { visual: ['exact value ', ''], generic: ' 21 ' },
    visual: { x: 10, y: 10, width: 30, height: 40 },
    bootstrap: 'loaded',
    unlisted: true,
  }
  const expected = (generic) => ({ nested: { visual: draft.nested.visual, generic }, visual: draft.visual, unlisted: true })
  const errors = {}
  assert.deepEqual(normalizeSection(genericSection, draft, errors), expected(21))
  const reset = rebuildSectionDefaults(section, draft)
  assert.deepEqual(normalizeSection(genericSection, reset, errors), expected(10))
  assert.deepEqual(errors, {})
  assert.equal(draft.nested.generic, ' 21 ')
  assert.equal(draft.bootstrap, 'loaded')
})

test('legacy section resets retain the ordinary default-rebuild behavior', () => {
  const section = {
    name: 'legacy',
    fields: [
      { path: 'legacy.count', default: 7 },
      { path: 'legacy.optional', default: null },
      { path: 'legacy.optional.child', default: 1 },
      { path: 'legacy.key', kind: { type: 'secret' } },
      { path: 'legacy.bootstrap', source: 'bootstrap' },
    ],
  }
  assert.deepEqual(rebuildSectionDefaults(section, { count: 12, optional: { child: 5 }, key: 'masked', old: true }), {
    count: 7,
    optional: null,
  })
})
