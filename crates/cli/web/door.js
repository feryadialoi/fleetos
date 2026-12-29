// The pages before signing in wear the console's theme.
document.documentElement.className = localStorage.getItem('fleetos-theme') || (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
