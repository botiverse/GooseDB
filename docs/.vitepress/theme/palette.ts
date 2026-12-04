// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

export const palettes = [
  { id: 'paper', label: 'Paper' },
  { id: 'slate', label: 'Slate' },
  { id: 'dark', label: 'Dark' },
] as const

export type Palette = (typeof palettes)[number]['id']

export const paletteKey = 'goose-docs-palette'
export const defaultPalette: Palette = 'paper'

export function isPalette(value: string | undefined): value is Palette {
  return palettes.some(({ id }) => id === value)
}

// VitePress runs its own appearance script immediately after this one.
export const paletteInitScript = `(() => {
  let palette = '${defaultPalette}'
  try {
    const saved = localStorage.getItem('${paletteKey}')
    if (${JSON.stringify(palettes.map(({ id }) => id))}.includes(saved)) palette = saved
    localStorage.setItem('vitepress-theme-appearance', palette === 'dark' ? 'dark' : 'light')
  } catch {}
  document.documentElement.dataset.palette = palette
  document.documentElement.classList.toggle('dark', palette === 'dark')
})()`
