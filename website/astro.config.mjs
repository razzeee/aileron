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
        {
          label: 'Get started',
          items: [
            { label: 'Overview', slug: 'index' },
            { label: 'Platform API and prior art', slug: 'platform-api' },
            {
              label: 'Set up Aileron',
              items: [
                { label: 'Test the Fedora preview', slug: 'testing-preview' },
                { label: 'Build from source', slug: 'build-from-source' },
              ],
            },
            { label: 'Run the demo', slug: 'development' },
            { label: 'Example: a repair café', slug: 'field-notes' },
          ],
        },
        {
          label: 'Build an app',
          items: [
            { label: 'Tasks and permissions', slug: 'app-developer-guide' },
            { label: 'Rust client', slug: 'rust-client' },
            { label: 'Tool calls and approval', slug: 'tool-calling' },
          ],
        },
        {
          label: 'Package and extend Aileron',
          items: [
            { label: 'Distribution packaging', slug: 'distro-packaging' },
            { label: 'Connect an inference engine', slug: 'runtime-protocol' },
          ],
        },
      ],
    }),
  ],
});
