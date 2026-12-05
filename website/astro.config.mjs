import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import { unified } from '@astrojs/markdown-remark';
import rehypeRaw from 'rehype-raw';
import { docsLinks, docsHeadings } from './markdown.mjs';

const base = '/aileron';

export default defineConfig({
  site: 'https://razzeee.github.io',
  base,
  outDir: '../site',
  markdown: {
    processor: unified({
      remarkPlugins: [docsHeadings],
      rehypePlugins: [rehypeRaw, [docsLinks, { base }]],
    }),
  },
  integrations: [
    starlight({
      title: 'Aileron',
      description: 'On-device model inference for Linux apps through the desktop portal.',
      logo: { src: '../crates/aileron/data/io.github.razzeee.aileron.svg' },
      favicon: '/images/aileron/app.svg',
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/razzeee/aileron' }],
      customCss: ['../docs/styles.css'],
      sidebar: [
        { label: 'Overview', slug: 'index' },
        { label: 'Try Aileron', slug: 'development' },
        { label: 'Build an app', items: ['app-developer-guide', 'tool-calling'] },
        {
          label: 'System reference',
          items: ['runtime-protocol', 'distro-packaging', 'request-lifecycle'],
        },
        { label: 'Field notes', slug: 'field-notes' },
      ],
    }),
  ],
});
