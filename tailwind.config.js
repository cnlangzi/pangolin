/** @type {import('tailwindcss').Config} */
module.exports = {
  // TailwindCSS auto-scans templates for class usage (purgecss).
  // `assets/app.js` is scanned too: the collapse script toggles
  // `w-16` and `justify-center`, and a class that lives only in the
  // script would otherwise be purged from the stylesheet.
  content: [
    './crates/admin/templates/**/*.html',
    './assets/**/*.html',
    './assets/app.js',
  ],
  theme: {
    extend: {
      colors: {
        // The red-orange of the KynoCDN mark. The opaque fill of
        // assets/logo.png averages #CA3B29; that stop is accent-500
        // because white text on it is 5.04:1. See docs/admin/ui-ux.md §8.
        accent: {
          50:  '#FFF4F1',
          100: '#FFE4DC',
          200: '#FFC7B8',
          300: '#F49A84',
          400: '#E56A52',
          500: '#CA3B29',
          600: '#B02F20',
          700: '#8F261A',
          800: '#742218',
          900: '#5C1C14',
          950: '#3A0E0A',
        },
        // Warm neutral remapped onto the slate class names the
        // templates already use. A cool grey canvas makes the mark
        // look pasted on.
        slate: {
          50:  '#FBF9F7',
          100: '#F6F2EE',
          200: '#EAE4DE',
          300: '#D9D2CC',
          400: '#ADA49C',
          500: '#746C66',
          600: '#5A504B',
          700: '#453C38',
          800: '#2A2320',
          900: '#1A1512',
          950: '#0F0B09',
        },
        // Functional colours. Amber is a warning, not the identity.
        success: '#10B981',
        warning: '#F59E0B',
        danger:  '#EF4444',
        info:    '#0284C7',
      },
      fontFamily: {
        sans: [
          'system-ui',
          '-apple-system',
          'BlinkMacSystemFont',
          '"Segoe UI"',
          'Roboto',
          '"Helvetica Neue"',
          'Arial',
          '"Noto Sans"',
          'sans-serif',
          '"Apple Color Emoji"',
          '"Segoe UI Emoji"',
          '"Segoe UI Symbol"',
          '"Noto Color Emoji"',
        ],
        mono: [
          'ui-monospace',
          'SFMono-Regular',
          '"SF Mono"',
          'Monaco',
          'Menlo',
          'Consolas',
          '"Liberation Mono"',
          '"Courier New"',
          'monospace',
        ],
      },
    },
  },
  plugins: [],
  darkMode: 'media', // follows the system dark mode
}
