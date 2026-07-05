import { test, expect } from 'vitest'
import i18n from './i18n'

test('falls back to english and switches to zh', async () => {
  await i18n.changeLanguage('en')
  expect(i18n.t('nav.wiki')).toBe('Wiki')
  await i18n.changeLanguage('zh')
  expect(i18n.t('nav.wiki')).toBe('知识库')
})

test('zh-CN resolves to zh (languageOnly)', async () => {
  await i18n.changeLanguage('zh-CN')
  expect(i18n.t('nav.settings')).toBe('设置')
})
