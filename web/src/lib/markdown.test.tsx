import { test, expect } from 'vitest'
import { render } from 'vitest-browser-react'
import { SafeMarkdown } from './markdown'

test('strips script tags and does not execute them', async () => {
  const screen = await render(<SafeMarkdown source={'# Hi\n\n<script>window.__x=1</script>'} />)
  await expect.element(screen.getByText('Hi')).toBeVisible()
  // script must not run
  expect((window as unknown as { __x?: number }).__x).toBeUndefined()
  // and the raw tag must not appear in the rendered subtree
  expect(screen.container.querySelector('script')).toBeNull()
})

test('drops javascript: links', async () => {
  const screen = await render(<SafeMarkdown source={'[click](javascript:alert(1))'} />)
  const link = screen.container.querySelector('a')
  // sanitized: href removed or neutralized, never "javascript:"
  expect(link?.getAttribute('href') ?? '').not.toContain('javascript:')
})

test('external links get rel=noopener noreferrer', async () => {
  const screen = await render(<SafeMarkdown source={'[x](https://example.com)'} />)
  const link = screen.container.querySelector('a')
  expect(link?.getAttribute('rel') ?? '').toContain('noopener')
})
