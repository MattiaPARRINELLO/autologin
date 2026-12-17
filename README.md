# CheckMate, landing page

Site vitrine de CheckMate, le compagnon d'émargement CESAR.

Cette branche ne contient que le site. Le code de l'application vit sur `main`.

## Développement

```bash
npm install
npm run dev
```

## Build

```bash
npm run build
```

Le build sort dans `dist/` avec des chemins relatifs, déployé sur GitHub Pages
par le workflow `.github/workflows/pages.yml` à chaque push sur `landing-page`.
