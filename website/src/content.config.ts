import { readFile } from 'node:fs/promises';
import { defineCollection } from 'astro:content';
import { glob } from 'astro/loaders';
import { docsSchema } from '@astrojs/starlight/schema';

const guides = glob({ base: '../docs', pattern: '*.md' });

export const collections = {
  docs: defineCollection({
    schema: docsSchema(),
    loader: {
      name: 'aileron-guides',
      load(context) {
        return guides.load({
          ...context,
          async parseData(entry) {
            // Use the repository guide's heading as Starlight's page title.
            const source = await readFile(entry.filePath!, 'utf8');
            const title = source.match(/^# (.+)$/m)?.[1];
            return context.parseData({ ...entry, data: { ...entry.data, title } });
          },
        });
      },
    },
  }),
};
