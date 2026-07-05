import Markdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import rehypeSanitize, { defaultSchema } from 'rehype-sanitize'

// Extend the default (already strict) schema: keep rel on anchors, no style attr.
const schema = {
  ...defaultSchema,
  attributes: {
    ...defaultSchema.attributes,
    a: [...(defaultSchema.attributes?.a ?? []), 'rel', 'target'],
  },
}

export function SafeMarkdown({ source }: { source: string }) {
  return (
    <div className='prose prose-sm max-w-none dark:prose-invert'>
      <Markdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[[rehypeSanitize, schema]]}
        components={{
          a: ({ href, children, ...props }) => {
            const safe = href && /^(https?:|mailto:|\/|#|\.)/i.test(href)
            return safe ? (
              <a href={href} rel='noopener noreferrer' target='_blank' {...props}>{children}</a>
            ) : (
              <span {...props}>{children}</span>
            )
          },
        }}
      >
        {source}
      </Markdown>
    </div>
  )
}
