import { useEffect, useRef, useState } from 'react'
import Lenis from 'lenis'

import dashboardImg from './assets/dark/dashboard.webp'
import welcomeImg from './assets/dark/welcome.webp'
import identifiantsImg from './assets/dark/identifiants.webp'
import signatureImg from './assets/dark/signature.webp'
import confirmationImg from './assets/dark/confirmation.webp'
import checkmateImg from './assets/checkmate.png'

const RELEASES_URL = 'https://github.com/MattiaPARRINELLO/autologin/releases/latest'
const REPO_URL = 'https://github.com/MattiaPARRINELLO/autologin'
const GUIDE_URL =
  'https://github.com/MattiaPARRINELLO/autologin/blob/main/watcher/docs/guide-utilisateur.md'
const PRIVACY_URL = 'https://github.com/MattiaPARRINELLO/autologin/blob/main/PRIVACY.md'
const LEGAL_URL =
  'https://github.com/MattiaPARRINELLO/autologin/blob/main/watcher/docs/mentions-legales.md'
const MEASURES_URL =
  'https://github.com/MattiaPARRINELLO/autologin/blob/main/watcher/docs/mesures-1.0.md'

const VERSION = '1.2.4'
const RELEASE_TAG = `watcher-v${VERSION}`
const RELEASES_BASE = `${REPO_URL}/releases`
const DOWNLOAD_BASE = `${REPO_URL}/releases/download/${RELEASE_TAG}`
const OS_COMMANDS = {
  windows: `$v="${VERSION}"; Invoke-WebRequest "${DOWNLOAD_BASE}/CheckMate-Setup-$v.exe" -OutFile "CheckMate-Setup-$v.exe"; Start-Process ".\\CheckMate-Setup-$v.exe"`,
  linux: `v=${VERSION}; curl -fL "${DOWNLOAD_BASE}/CheckMate-linux-$v.tar.gz" | tar -xz && "./CheckMate-linux-$v/install.sh"`,
}

const captures = [
  {
    id: 'dashboard',
    title: 'Tableau de bord',
    tag: 'Vue d’ensemble',
    description:
      'L’état de la surveillance, le prochain créneau et ta signature enregistrée en un coup d’œil.',
    image: dashboardImg,
    alt: 'Capture sombre du tableau de bord CheckMate 1.2.4 : Hors créneau, prochain créneau dans 18 h 10, signature enregistrée.',
  },
  {
    id: 'confirmation',
    title: 'Confirmation',
    tag: 'Émargement',
    description:
      'Quand CESAR ouvre l’émargement, CheckMate te demande ton accord avant de signer.',
    image: confirmationImg,
    alt: 'Capture sombre de la fenêtre de confirmation CheckMate : Mathématiques, Es-tu présent en cours, Je suis présent ou Je suis absent.',
  },
  {
    id: 'welcome',
    title: 'Assistant',
    tag: 'Mise en route',
    description:
      'Cinq étapes, deux minutes, et rien à installer à côté. Tout reste local jusqu’à la validation.',
    image: welcomeImg,
    alt: 'Capture sombre de l’assistant CheckMate, étape Bienvenue : deux minutes suffisent.',
  },
  {
    id: 'identifiants',
    title: 'Identifiants CESAR',
    tag: 'Connexion',
    description:
      'Ton identifiant et ton mot de passe vont dans le trousseau du système, jamais dans un serveur tiers.',
    image: identifiantsImg,
    alt: 'Capture sombre de l’étape Identifiants CESAR de l’assistant CheckMate.',
  },
  {
    id: 'signature',
    title: 'Signature',
    tag: 'Personnalisation',
    description:
      'Dessinée une fois au doigt ou à la souris, elle est rejouée à l’identique à chaque émargement.',
    image: signatureImg,
    alt: 'Capture sombre de l’étape Signature de l’assistant CheckMate.',
  },
]

const steps = [
  { id: 'idle', label: 'En attente du créneau' },
  { id: 'polling', label: 'Vérification de CESAR' },
  { id: 'detected', label: 'Émargement détecté' },
  { id: 'confirm', label: 'Confirmation demandée' },
  { id: 'signing', label: 'Signature rejouée' },
  { id: 'signed', label: 'Créneau signé' },
]

const stepIndex = {
  idle: 0,
  polling: 1,
  detected: 3,
  signing: 4,
  signed: 6,
  absent: 4,
  manual: 6,
}

const faq = [
  {
    q: 'Est-ce que CheckMate signe sans moi ?',
    a: 'Non. Rien n’est signé avant que tu répondes « Je suis présent ». Fermer la fenêtre ou laisser le délai expirer ne déclenche aucune signature : une notification « Émargement raté » s’affiche et la demande peut revenir plus tard.',
  },
  {
    q: 'Où restent mes identifiants et ma signature ?',
    a: 'Sur ton ordinateur. Le mot de passe va dans le trousseau du système quand c’est possible, la signature dans un fichier local. Rien n’est envoyé à un serveur CheckMate : seules les requêtes vers CESAR sortent de la machine.',
  },
  {
    q: 'Faut-il laisser un onglet CESAR ouvert ?',
    a: 'Non. Pendant l’attente, aucun navigateur n’est visible. Chrome for Testing s’ouvre seulement au moment de signer, rejoue ton tracé, valide puis se referme.',
  },
  {
    q: 'Que se passe-t-il si je ne réponds pas ?',
    a: 'Au bout du délai (300 s par défaut), la fenêtre se ferme sans rien signer. Une notification critique t’avertit, et CheckMate peut te reproposer la demande après 300 s par défaut.',
  },
  {
    q: 'Ça marche sur quels systèmes ?',
    a: 'Windows 10 et 11 avec l’installeur, ou une distribution Linux avec systemd via l’archive et install.sh. La machine doit rester allumée et ta session ouverte pendant le cours.',
  },
  {
    q: 'Est-ce que c’est affilié à CESAR ou à mon école ?',
    a: 'Non. CheckMate est un projet indépendant sous licence MIT, sans lien avec CESAR, Emineo Education ou ton établissement. Il signe uniquement ta présence, pour un cours auquel tu assistes réellement.',
  },
]

const metrics = [
  { value: '3 ms', label: 'démarrage CLI (p95)' },
  { value: '4,56 Mio', label: 'mémoire au démarrage' },
  { value: '10 s', label: 'entre deux vérifications' },
  { value: '0', label: 'requête hors créneau' },
]

const comparisons = [
  {
    id: 'startup',
    tab: 'Démarrage',
    label: 'Démarrage en ligne de commande (p95)',
    python: 963,
    rust: 3,
    pythonLabel: '963 ms',
    rustLabel: '3 ms',
    ratio: '320× plus rapide',
    detail: '3 ms au lieu de 963 ms',
    note: '20 exécutions après échauffement, valeur p95.',
  },
  {
    id: 'memory',
    tab: 'Mémoire',
    label: 'Mémoire au démarrage (RSS)',
    python: 43.5,
    rust: 4.56,
    pythonLabel: '43,5 Mio',
    rustLabel: '4,56 Mio',
    ratio: '9,5× moins de mémoire',
    detail: '4,56 Mio au lieu de 43,5 Mio',
    note: 'Pic de mémoire RSS mesuré au démarrage.',
  },
  {
    id: 'installer',
    tab: 'Installeur',
    label: 'Taille de l’installeur Windows',
    python: 47.51,
    rust: 6.51,
    pythonLabel: '47,51 Mio',
    rustLabel: '6,51 Mio',
    ratio: '86 % plus léger',
    detail: '6,51 Mio au lieu de 47,51 Mio',
    note: 'Artefacts publiés sur GitHub.',
  },
]

const trustItems = [
  {
    icon: 'close',
    title: 'Signer sans ton accord',
    text: 'Rien n’est signé avant que tu répondes « Je suis présent ». Fermer la fenêtre ou laisser le délai expirer ne déclenche aucune signature.',
  },
  {
    icon: 'eye',
    title: 'Lire tes notes ou tes absences',
    text: 'CheckMate ne connaît ni tes résultats, ni tes justificatifs, ni tes absences. Son seul rôle est de surveiller l’émargement et de signer ta présence.',
  },
  {
    icon: 'lock',
    title: 'Contourner un captcha ou une 2FA',
    text: 'Si CESAR demande une vérification supplémentaire ou une double authentification, CheckMate ne la contourne pas.',
  },
  {
    icon: 'power',
    title: 'Travailler ordinateur éteint',
    text: 'La machine doit rester allumée et ta session ouverte pendant le cours. Hors créneau, rien ne tourne et aucune requête ne part.',
  },
  {
    icon: 'user',
    title: 'Signer pour quelqu’un d’autre',
    text: 'Il n’utilise que ton compte et ta signature, pour un cours auquel tu assistes réellement. Toute falsification est un usage détourné.',
  },
  {
    icon: 'link',
    title: 'Se faire passer pour CESAR',
    text: 'CheckMate est un projet indépendant sous licence MIT, sans lien avec CESAR, Emineo Education ou ton établissement.',
  },
]

const releases = [
  {
    kind: 'Majeure',
    version: '1.0.0',
    date: '9 décembre 2026',
    title: 'Le moteur Rust arrive',
    text: 'CheckMate est réécrit de fond en comble : un seul binaire natif, sans Python ni dépendance à installer.',
    bullets: [
      'Un seul binaire natif, sans Python',
      'Interface, notifications et mises à jour natives',
      '320× plus rapide au démarrage, 86 % plus léger',
    ],
    link: `${REPO_URL}/releases/tag/watcher-v1.0.0`,
  },
  {
    kind: 'Mineure',
    version: '1.2.0',
    date: '14 décembre 2026',
    title: 'L’assistance à distance',
    text: 'Le support passe par des commandes signées reçues en long-poll : interface d’assistance refondue, retour arrière ciblé et vérification de la connexion CESAR.',
    bullets: [
      'Commandes d’assistance signées',
      'Retour arrière vers une version cible',
      'Chromium installé hors de la boucle de surveillance',
    ],
    link: `${REPO_URL}/releases/tag/watcher-v1.2.0`,
  },
  {
    kind: 'Patch',
    version: '1.2.4',
    date: '17 décembre 2026',
    title: 'Signature plus fiable',
    text: 'Les correctifs de la dernière version : popup de signature fiabilisée sous Windows, pointeur levé entre les traits et déclencheur JerkMate corrigé.',
    bullets: [
      'Popup de signature fiabilisée sous Windows',
      'Tracé plus propre, pointeur levé entre les traits',
      'Déclencheur JerkMate et support corrigés',
    ],
    link: `${REPO_URL}/releases/tag/watcher-v1.2.4`,
  },
]

const marqueeItems = [
  'Surveillance locale',
  'Signature fidèle',
  '10 s entre deux vérifications',
  '0 requête hors créneau',
  'Windows 10/11',
  'Linux systemd',
  'Licence MIT',
  'Aucun serveur CheckMate',
]

function Icon({ name, size = 20 }) {
  const common = {
    width: size,
    height: size,
    viewBox: '0 0 24 24',
    fill: 'none',
    stroke: 'currentColor',
    strokeWidth: 1.7,
    strokeLinecap: 'round',
    strokeLinejoin: 'round',
    'aria-hidden': true,
    focusable: false,
  }
  if (name === 'download') {
    return (
      <svg {...common}>
        <path d="M12 3v12" />
        <path d="m7 11 5 5 5-5" />
        <path d="M4 20h16" />
      </svg>
    )
  }
  if (name === 'arrow') {
    return (
      <svg {...common}>
        <path d="M5 12h14" />
        <path d="m13 6 6 6-6 6" />
      </svg>
    )
  }
  if (name === 'check') {
    return (
      <svg {...common}>
        <path d="m5 12.5 4.5 4.5L19 7" />
      </svg>
    )
  }
  if (name === 'clock') {
    return (
      <svg {...common}>
        <circle cx="12" cy="12" r="8.5" />
        <path d="M12 7.5V12l3 2" />
      </svg>
    )
  }
  if (name === 'shield') {
    return (
      <svg {...common}>
        <path d="M12 3.5 5.5 6v5.4c0 4 2.6 7.2 6.5 9.1 3.9-1.9 6.5-5.1 6.5-9.1V6L12 3.5Z" />
        <path d="m9 12 2.1 2.1L15.2 10" />
      </svg>
    )
  }
  if (name === 'pen') {
    return (
      <svg {...common}>
        <path d="M4 20c2.7-.4 4.6-1.5 6.2-3.2L19 8c.8-.8.8-2.1 0-2.9l-.1-.1c-.8-.8-2.1-.8-2.9 0L7.2 13.8C5.5 15.4 4.4 17.3 4 20Z" />
        <path d="m14 7 3 3" />
      </svg>
    )
  }
  if (name === 'lock') {
    return (
      <svg {...common}>
        <rect x="5" y="10" width="14" height="10" rx="2.5" />
        <path d="M8.5 10V7.5a3.5 3.5 0 0 1 7 0V10" />
        <path d="M12 14v2.5" />
      </svg>
    )
  }
  if (name === 'chevron') {
    return (
      <svg {...common}>
        <path d="m6 9 6 6 6-6" />
      </svg>
    )
  }
  if (name === 'spark') {
    return (
      <svg {...common}>
        <path d="M12 3.5 13.8 9l5.2 1.8-5.2 1.8L12 18l-1.8-5.4L5 10.8 10.2 9 12 3.5Z" />
      </svg>
    )
  }
  if (name === 'close') {
    return (
      <svg {...common}>
        <path d="m6 6 12 12M18 6 6 18" />
      </svg>
    )
  }
  if (name === 'windows') {
    return (
      <svg {...common}>
        <path d="M4 5.5 11 4.5v7H4v-6ZM13 4.2 20 3.2v8.3h-7V4.2ZM4 12.5h7v7L4 18.5v-6ZM13 12.5h7v8.3l-7-1v-7.3Z" />
      </svg>
    )
  }
  if (name === 'terminal') {
    return (
      <svg {...common}>
        <path d="m5 7 5 5-5 5" />
        <path d="M12.5 17H19" />
      </svg>
    )
  }
  if (name === 'copy') {
    return (
      <svg {...common}>
        <rect x="9" y="9" width="10" height="11" rx="2" />
        <path d="M5 15V6a2 2 0 0 1 2-2h8" />
      </svg>
    )
  }
  if (name === 'eye') {
    return (
      <svg {...common}>
        <path d="M3.5 12s3-6 8.5-6 8.5 6 8.5 6-3 6-8.5 6-8.5-6-8.5-6Z" />
        <circle cx="12" cy="12" r="2.5" />
      </svg>
    )
  }
  if (name === 'power') {
    return (
      <svg {...common}>
        <path d="M12 3v8" />
        <path d="M7.5 6.5a7 7 0 1 0 9 0" />
      </svg>
    )
  }
  if (name === 'user') {
    return (
      <svg {...common}>
        <circle cx="12" cy="8" r="3.5" />
        <path d="M5 20c1.2-3.2 3.7-4.8 7-4.8s5.8 1.6 7 4.8" />
      </svg>
    )
  }
  if (name === 'link') {
    return (
      <svg {...common}>
        <path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1.4 1.4" />
        <path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1.4-1.4" />
      </svg>
    )
  }
  if (name === 'replay') {
    return (
      <svg {...common}>
        <path d="M4 10a8 8 0 1 1 2.3 6.3" />
        <path d="M4 5v5h5" />
      </svg>
    )
  }
  return null
}

function useScrollReveal() {
  useEffect(() => {
    const elements = Array.from(document.querySelectorAll('[data-reveal]'))
    if (!('IntersectionObserver' in window)) {
      elements.forEach((element) => {
        element.dataset.in = 'true'
      })
      return undefined
    }

    const rows = new Map()
    elements.forEach((element) => {
      const rect = element.getBoundingClientRect()
      const rowKey = Math.round((rect.top + window.scrollY) / 32)
      if (!rows.has(rowKey)) rows.set(rowKey, [])
      rows.get(rowKey).push({ element, left: rect.left, right: rect.right })
    })
    rows.forEach((row) => {
      const min = Math.min(...row.map((item) => item.left))
      const max = Math.max(...row.map((item) => item.right))
      const span = max - min
      if (span <= 0) return
      row.forEach(({ element, left }) => {
        const delay = Math.round(((left - min) / span) * 170)
        if (delay > 0) element.style.setProperty('--hdelay', `${delay}ms`)
      })
    })

    const observer = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (entry.isIntersecting) {
            entry.target.dataset.in = 'true'
            observer.unobserve(entry.target)
          }
        })
      },
      { rootMargin: '0px 0px -8% 0px', threshold: 0.06 },
    )
    elements.forEach((element) => observer.observe(element))
    return () => observer.disconnect()
  }, [])
}

function useSmoothScroll() {
  useEffect(() => {
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) return undefined
    const lenis = new Lenis({
      duration: 1.15,
      smoothWheel: true,
      wheelMultiplier: 0.95,
      touchMultiplier: 1.4,
    })
    let frame = 0
    const raf = (time) => {
      lenis.raf(time)
      frame = requestAnimationFrame(raf)
    }
    frame = requestAnimationFrame(raf)

    const handleClick = (event) => {
      const link = event.target.closest('a[href^="#"]')
      if (!link) return
      const hash = link.getAttribute('href')
      if (!hash || hash.length < 2) return
      const target = document.querySelector(hash)
      if (!target) return
      event.preventDefault()
      lenis.scrollTo(target, { duration: 1.25 })
      window.history.replaceState(null, '', hash)
    }
    document.addEventListener('click', handleClick)
    return () => {
      cancelAnimationFrame(frame)
      document.removeEventListener('click', handleClick)
      lenis.destroy()
    }
  }, [])
}

const RULER_TICKS = Array.from({ length: 101 }, (_, value) => value)
const SNOW_FLAKES = Array.from({ length: 10 }, (_, value) => value)

function ScrollRuler() {
  const boardRef = useRef(null)
  const [docHeight, setDocHeight] = useState(0)
  const [percent, setPercent] = useState(0)
  const targetRef = useRef(0)
  const currentRef = useRef(0)

  useEffect(() => {
    const measure = () => {
      const height = document.documentElement.scrollHeight
      setDocHeight((previous) => (Math.abs(previous - height) > 2 ? height : previous))
    }
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(document.body)
    window.addEventListener('resize', measure)
    return () => {
      observer.disconnect()
      window.removeEventListener('resize', measure)
    }
  }, [])

  useEffect(() => {
    const update = () => {
      const max = document.documentElement.scrollHeight - window.innerHeight
      targetRef.current = max > 0 ? Math.min(1, Math.max(0, window.scrollY / max)) : 0
    }
    let frame = 0
    const tick = () => {
      currentRef.current += (targetRef.current - currentRef.current) * 0.16
      if (Math.abs(targetRef.current - currentRef.current) < 0.0004) {
        currentRef.current = targetRef.current
      }
      const next = Math.round(currentRef.current * 100)
      setPercent((previous) => (previous === next ? previous : next))
      if (boardRef.current) {
        boardRef.current.style.transform = `translate3d(0, ${-window.scrollY}px, 0)`
      }
      frame = requestAnimationFrame(tick)
    }
    update()
    window.addEventListener('scroll', update, { passive: true })
    window.addEventListener('resize', update)
    frame = requestAnimationFrame(tick)
    return () => {
      cancelAnimationFrame(frame)
      window.removeEventListener('scroll', update)
      window.removeEventListener('resize', update)
    }
  }, [])

  const digits = String(percent).padStart(3, '0').split('').map(Number)

  return (
    <aside className="ruler" aria-hidden="true">
      <div
        className="ruler-board"
        ref={boardRef}
        style={{ height: docHeight ? `${docHeight}px` : '100%' }}
      >
        {RULER_TICKS.map((value) => {
          const major = value % 5 === 0
          return (
            <span
              key={value}
              className={`ruler-tick${major ? ' is-major' : ''}`}
              style={{ top: `${value}%` }}
            >
              {major && <em>{String(value).padStart(2, '0')}</em>}
            </span>
          )
        })}
      </div>

      <div className="ruler-needle">
        <span className="ruler-needle-line" />
        <span className="ruler-readout">
          <span className="ruler-digits">
            {digits.map((digit, index) => (
              <span
                className="ruler-digit-col"
                key={index}
                style={{ transform: `translateY(${-digit}em)` }}
              >
                {'0123456789'.split('').map((character) => (
                  <span key={character}>{character}</span>
                ))}
              </span>
            ))}
            <span className="ruler-percent">%</span>
          </span>
        </span>
      </div>
    </aside>
  )
}

function Snowfall() {
  return (
    <div className="snow" aria-hidden="true">
      {['left', 'right'].map((side, sideIndex) => (
        <div className={`snow-gutter snow-gutter--${side}`} key={side}>
          {SNOW_FLAKES.map((value) => {
            const seed = value + sideIndex * 41
            const size = (2.2 + ((seed * 7) % 6) * 0.36).toFixed(2)
            const left = 6 + ((seed * 29) % 86)
            const duration = 15 + ((seed * 11) % 8)
            const delay = -(((seed * 13) % duration) + seed * 0.37)
            const drift = ((seed % 5) - 2) * 3
            const opacity = (0.24 + ((seed * 3) % 5) * 0.07).toFixed(2)
            return (
              <span
                className="snow-flake"
                key={value}
                style={{
                  left: `${left}%`,
                  '--size': `${size}px`,
                  '--drift': `${drift}px`,
                  '--duration': `${duration}s`,
                  '--delay': `${delay.toFixed(2)}s`,
                  opacity,
                }}
              />
            )
          })}
        </div>
      ))}
    </div>
  )
}

function SectionHud({ index, title, note }) {
  return (
    <div className="section-hud">
      <div className="container hud-inner">
        <p className="hud-left">
          <span className="hud-index">{index}</span>
          <span className="hud-slash">/</span>
          <span>{title}</span>
        </p>
        <p className="hud-note">{note}</p>
      </div>
    </div>
  )
}

function handleSpotlight(event) {
  const card = event.target.closest('.bento-card, .trust-card, .release-card, .comparator')
  if (!card) return
  const rect = card.getBoundingClientRect()
  card.style.setProperty('--mx', `${event.clientX - rect.left}px`)
  card.style.setProperty('--my', `${event.clientY - rect.top}px`)
}

function SignaturePath({ drawing = false, className = '' }) {
  return (
    <svg
      className={`signature-svg ${drawing ? 'is-drawing' : ''} ${className}`}
      viewBox="0 0 420 130"
      aria-hidden="true"
      focusable="false"
    >
      <path
        className="signature-stroke"
        d="M22 82 C 48 24, 70 22, 82 68 S 112 120, 142 62 S 188 22, 216 74 S 274 122, 300 62 S 352 30, 396 76"
      />
    </svg>
  )
}

function Nav() {
  return (
    <header className="nav-wrap">
      <nav className="nav container" aria-label="Navigation principale">
        <a className="brand" href="#haut" aria-label="CheckMate, retour en haut">
          <img src={checkmateImg} alt="" width="28" height="28" />
          <span>CheckMate</span>
        </a>

        <div className="nav-links">
          <a href="#fonctionnement">Fonctionnement</a>
          <a href="#simulation">Simulation</a>
          <a href="#captures">Captures</a>
          <a href="#chiffres">Chiffres</a>
          <a href="#limites">Limites</a>
          <a href="#versions">Versions</a>
          <a href="#faq">FAQ</a>
        </div>

        <a className="btn btn--primary btn--sm" href={RELEASES_URL}>
          <Icon name="download" size={16} />
          Télécharger
        </a>
      </nav>
    </header>
  )
}

function Hero() {
  const [system, setSystem] = useState('windows')
  const [copied, setCopied] = useState(false)
  const copyTimer = useRef(0)

  useEffect(() => () => window.clearTimeout(copyTimer.current), [])

  const selectSystem = (next) => {
    setSystem(next)
    setCopied(false)
  }

  const copyCommand = async () => {
    const command = OS_COMMANDS[system]
    try {
      await navigator.clipboard.writeText(command)
    } catch {
      const area = document.createElement('textarea')
      area.value = command
      area.style.position = 'fixed'
      area.style.opacity = '0'
      document.body.appendChild(area)
      area.select()
      document.execCommand('copy')
      document.body.removeChild(area)
    }
    setCopied(true)
    window.clearTimeout(copyTimer.current)
    copyTimer.current = window.setTimeout(() => setCopied(false), 2200)
  }

  return (
    <div className="hud-section" id="haut">
      <SectionHud index="00" title="CheckMate" note="L’émargement CESAR sans y penser" />
      <section className="hero">
      <div className="hero-glow" aria-hidden="true" />
      <div className="hero-grid" aria-hidden="true" />

      <div className="container hero-inner">
        <a className="hero-badge" href="#captures">
          <span className="badge-dot" />
          CheckMate 1.2.4
          <span className="badge-sep" />
          Windows et Linux
          <Icon name="arrow" size={14} />
        </a>

        <h1>
          L’émargement CESAR,
          <br />
          <span className="text-gradient">sans y penser.</span>
        </h1>

        <p className="hero-lede">
          CheckMate surveille tes créneaux, te prévient quand le formateur ouvre l’émargement et
          rejoue ta signature après ta confirmation. Aucun onglet à garder ouvert.
        </p>

        <div className="hero-actions">
          <div className="os-switch" role="group" aria-label="Choisir le système d’exploitation">
            <button
              type="button"
              className={`os-option${system === 'windows' ? ' is-active' : ''}`}
              aria-pressed={system === 'windows'}
              onClick={() => selectSystem('windows')}
            >
              <Icon name="windows" size={15} />
              Windows
            </button>
            <button
              type="button"
              className={`os-option${system === 'linux' ? ' is-active' : ''}`}
              aria-pressed={system === 'linux'}
              onClick={() => selectSystem('linux')}
            >
              <Icon name="terminal" size={15} />
              Linux
            </button>
          </div>
          <a className="btn btn--primary btn--lg" href={RELEASES_URL}>
            <Icon name="download" size={18} />
            Télécharger pour {system === 'windows' ? 'Windows' : 'Linux'}
          </a>
          <a className="btn btn--ghost btn--lg" href="#simulation">
            Voir la simulation
            <Icon name="arrow" size={16} />
          </a>
        </div>

        <div className="command-card" data-reveal style={{ '--delay': '340ms' }}>
          <div className="command-head">
            <span className="frame-dots" aria-hidden="true">
              <i />
              <i />
              <i />
            </span>
            <span className="command-title">
              {system === 'windows' ? 'PowerShell' : 'Terminal Linux'}
            </span>
            <span className="command-version">CheckMate {VERSION}</span>
          </div>
          <div className="command-row">
            <code>{OS_COMMANDS[system]}</code>
            <button type="button" className="copy-button" onClick={copyCommand}>
              <Icon name={copied ? 'check' : 'copy'} size={14} />
              {copied ? 'Copié' : 'Copier'}
            </button>
          </div>
        </div>

        <p className="hero-meta">
          <span>Gratuit</span>
          <span>Licence MIT</span>
          <span>Windows 10/11</span>
          <span>Linux systemd</span>
        </p>

        <div className="hero-stage">
          <div className="stage-halo" aria-hidden="true" />

          <figure className="app-frame">
            <div className="app-frame-bar">
              <span className="frame-dots" aria-hidden="true">
                <i />
                <i />
                <i />
              </span>
              <span className="frame-title">CheckMate · Tableau de bord</span>
              <span className="frame-badge">v1.2.4</span>
            </div>
            <img
              src={dashboardImg}
              alt="Capture réelle du tableau de bord CheckMate en thème sombre : Hors créneau, prochain créneau dans 18 h 10, signature enregistrée."
              width="1646"
              height="1448"
              loading="eager"
            />
          </figure>

          <div className="float-card float-card--status" aria-hidden="true">
            <div className="status-card-top">
              <img src={checkmateImg} alt="" width="24" height="24" />
              <span>CheckMate</span>
              <span className="status-card-live">
                <i />
                En veille
              </span>
            </div>
            <strong>Hors créneau</strong>
            <span className="status-card-sub">Reprise vendredi à 09:00</span>
            <div className="status-card-foot">
              <span>Vérification</span>
              <span>toutes les 10 s</span>
            </div>
          </div>

          <figure className="float-card float-card--confirm" aria-hidden="true">
            <img src={confirmationImg} alt="" width="790" height="691" loading="eager" />
          </figure>
        </div>
      </div>
    </section>
    </div>
  )
}

function Metrics() {
  return (
    <section className="metrics" aria-label="Chiffres clés">
      <div className="container metrics-grid">
        {metrics.map((metric, index) => (
          <div
            className="metric"
            key={metric.label}
            data-reveal
            style={{ '--delay': `${index * 60}ms` }}
          >
            <span className="metric-value">{metric.value}</span>
            <span className="metric-label">{metric.label}</span>
          </div>
        ))}
      </div>
    </section>
  )
}

function Features() {
  return (
    <div className="hud-section" id="fonctionnement">
      <SectionHud index="01" title="Fonctionnement" note="Une boucle locale, sans onglet ouvert" />
      <section className="section features">
      <div className="container">
        <div className="section-head" data-reveal>
          <span className="section-kicker">
            <Icon name="spark" size={15} />
            Fonctionnement
          </span>
          <h2>Il fait le travail. Tu gardes la main.</h2>
          <p>
            Une boucle locale, sans onglet ouvert ni serveur intermédiaire. CheckMate attend, vérifie,
            demande, signe, puis se tait jusqu’au créneau suivant.
          </p>
        </div>

        <div className="bento">
          <article className="bento-card bento-card--wide" data-reveal>
            <div className="card-icon">
              <Icon name="clock" />
            </div>
            <h3>Toujours au bon créneau</h3>
            <p>
              Il vérifie CESAR toutes les 10 secondes pendant tes plages de cours. En dehors, il
              dort : aucune requête, aucun navigateur ouvert.
            </p>
            <div className="schedule-visual" aria-hidden="true">
              <div className="schedule-row">
                <span className="schedule-days">
                  <i className="is-on">L</i>
                  <i className="is-on">M</i>
                  <i className="is-on">M</i>
                  <i className="is-on">J</i>
                  <i className="is-on">V</i>
                  <i>S</i>
                  <i>D</i>
                </span>
                <span className="schedule-status">
                  <i />
                  Hors créneau · reprise à 09:00
                </span>
              </div>
              <div className="slot">
                <div className="slot-top">
                  <span>09:00 - 12:00</span>
                  <span>Matin</span>
                </div>
                <div className="slot-bar">
                  <span style={{ width: '72%' }} />
                </div>
              </div>
              <div className="slot">
                <div className="slot-top">
                  <span>13:30 - 16:30</span>
                  <span>Après-midi</span>
                </div>
                <div className="slot-bar">
                  <span style={{ width: '46%' }} />
                </div>
              </div>
            </div>
          </article>

          <article className="bento-card" data-reveal style={{ '--delay': '80ms' }}>
            <div className="card-icon">
              <Icon name="shield" />
            </div>
            <h3>Rien n’est signé sans toi</h3>
            <p>
              Une notification, une fenêtre, trois réponses claires. Tu restes maître de chaque
              émargement.
            </p>
            <figure className="card-shot card-shot--confirm">
              <img
                src={confirmationImg}
                alt="Capture de la fenêtre de confirmation CheckMate pour un cours de Mathématiques."
                width="790"
                height="691"
                loading="lazy"
              />
            </figure>
          </article>

          <article className="bento-card" data-reveal style={{ '--delay': '120ms' }}>
            <div className="card-icon">
              <Icon name="pen" />
            </div>
            <h3>Ta signature, pas un tampon</h3>
            <p>
              Dessinée une fois ou importée en PNG/JPG, elle est rejouée trait pour trait dans
              Chrome, puis la fenêtre se referme.
            </p>
            <div className="signature-visual" aria-hidden="true">
              <SignaturePath drawing />
              <span className="signature-chip">Traits fidèlement rejoués</span>
            </div>
          </article>

          <article className="bento-card bento-card--wide" data-reveal style={{ '--delay': '160ms' }}>
            <div className="card-icon">
              <Icon name="lock" />
            </div>
            <h3>Tes données restent chez toi</h3>
            <p>
              Identifiants dans le trousseau du système, signature dans un fichier local. Aucun
              serveur CheckMate : seules les requêtes vers CESAR sortent de ta machine.
            </p>
            <ul className="privacy-list">
              <li>
                <span className="privacy-check">
                  <Icon name="check" size={14} />
                </span>
                <span>
                  <strong>Identifiants</strong>
                  Trousseau du système
                </span>
              </li>
              <li>
                <span className="privacy-check">
                  <Icon name="check" size={14} />
                </span>
                <span>
                  <strong>Signature</strong>
                  Fichier local
                </span>
              </li>
              <li>
                <span className="privacy-check">
                  <Icon name="check" size={14} />
                </span>
                <span>
                  <strong>Requêtes</strong>
                  Uniquement vers CESAR
                </span>
              </li>
            </ul>
          </article>
        </div>
      </div>
    </section>
    </div>
  )
}

function Marquee() {
  const repeated = [...marqueeItems, ...marqueeItems]
  return (
    <div className="marquee" aria-hidden="true">
      <div className="marquee-track">
        {[0, 1].map((group) => (
          <div className="marquee-group" key={group}>
            {repeated.map((item, index) => (
              <span className="marquee-item" data-text={item} key={`${group}-${item}-${index}`}>
                <i />
              </span>
            ))}
          </div>
        ))}
      </div>
    </div>
  )
}

function Simulator() {
  const [phase, setPhase] = useState('idle')
  const timers = useRef([])

  const clearTimers = () => {
    timers.current.forEach((timer) => window.clearTimeout(timer))
    timers.current = []
  }

  useEffect(() => clearTimers, [])

  const later = (delay, callback) => {
    const timer = window.setTimeout(callback, delay)
    timers.current.push(timer)
  }

  const start = () => {
    clearTimers()
    setPhase('polling')
    later(1500, () => setPhase('detected'))
  }

  const present = () => {
    clearTimers()
    setPhase('signing')
    later(1800, () => setPhase('signed'))
  }

  const absent = () => {
    clearTimers()
    setPhase('absent')
  }

  const manual = () => {
    clearTimers()
    setPhase('manual')
  }

  const reset = () => {
    clearTimers()
    setPhase('idle')
  }

  const status = {
    idle: 'Lance la simulation pour dérouler un émargement complet, sans compte CESAR.',
    polling: 'CheckMate interroge CESAR. Prochaine vérification dans 10 secondes.',
    detected: 'Émargement ouvert pour Mathématiques. CheckMate attend ta réponse.',
    signing: 'Chrome for Testing s’ouvre, rejoue ta signature et valide.',
    signed: 'C’est signé. Le navigateur s’est refermé, la surveillance reprend au prochain créneau.',
    absent: 'Créneau marqué absent. Rien n’est signé, la surveillance s’arrête pour ce créneau.',
    manual: 'Tu as signé directement sur CESAR. CheckMate s’arrête pour ce créneau.',
  }[phase]

  const canReset = phase === 'signed' || phase === 'absent' || phase === 'manual'
  const activeIndex = stepIndex[phase] ?? 0

  return (
    <div className="hud-section" id="simulation">
      <SectionHud index="02" title="Simulation" note="Déroule un émargement complet" />
      <section className="section simulator">
      <div className="container">
        <div className="section-head section-head--left" data-reveal>
          <span className="section-kicker">
            <Icon name="spark" size={15} />
            Simulation interactive
          </span>
          <h2>Ouvre l’émargement, comme en cours.</h2>
          <p>
            Clique pour lancer un créneau. Tu verras la vérification, la notification, la demande de
            confirmation et la signature se dérouler.
          </p>
        </div>

        <div className="sim-grid">
          <div className="sim-panel" data-reveal>
            <ol className="sim-steps">
              {steps.map((step, index) => {
                const state =
                  canReset || activeIndex > index
                    ? 'is-done'
                    : activeIndex === index
                      ? 'is-active'
                      : ''
                return (
                  <li key={step.id} className={state}>
                    <span className="step-dot">
                      {(canReset && phase !== 'absent') || activeIndex > index ? (
                        <Icon name="check" size={12} />
                      ) : null}
                    </span>
                    <span>{step.label}</span>
                  </li>
                )
              })}
            </ol>

            <div className="sim-status" aria-live="polite">
              <span className="status-dot" />
              <p>{status}</p>
            </div>

            <div className="sim-actions">
              {phase === 'idle' && (
                <button type="button" className="btn btn--primary" onClick={start}>
                  Simuler l’ouverture
                  <Icon name="arrow" size={16} />
                </button>
              )}
              {phase === 'polling' && (
                <button type="button" className="btn btn--primary" onClick={start} disabled>
                  Vérification…
                </button>
              )}
              {phase === 'detected' && (
                <p className="sim-hint">Réponds dans la fenêtre à droite.</p>
              )}
              {phase === 'signing' && <p className="sim-hint">Signature en cours…</p>}
              {canReset && (
                <button type="button" className="btn btn--ghost" onClick={reset}>
                  Rejouer la simulation
                </button>
              )}
            </div>
          </div>

          <div className="sim-stage" data-reveal style={{ '--delay': '100ms' }}>
            <div className="sim-stage-glow" aria-hidden="true" />

            {phase === 'idle' && (
              <div className="sim-idle">
                <div className="mini-notification">
                  <img src={checkmateImg} alt="" width="34" height="34" />
                  <div>
                    <strong>CheckMate</strong>
                    <span>Mathématiques</span>
                    <p>Es-tu présent en cours ?</p>
                  </div>
                </div>
                <p className="sim-stage-caption">
                  En attente d’un émargement. Aucun navigateur n’est ouvert.
                </p>
              </div>
            )}

            {phase === 'polling' && (
              <div className="sim-polling" aria-hidden="true">
                <span className="poll-ring" />
                <strong>Vérification de CESAR…</strong>
                <span>Toutes les 10 secondes, uniquement en créneau.</span>
                <div className="poll-bar">
                  <i />
                </div>
              </div>
            )}

            {phase === 'detected' && (
              <div className="confirm-mock" role="group" aria-label="Fenêtre de confirmation simulée">
                <div className="confirm-bar">
                  <img src={checkmateImg} alt="" width="26" height="26" />
                  <span>CheckMate</span>
                  <Icon name="close" size={16} />
                </div>
                <div className="confirm-body">
                  <div className="confirm-top">
                    <span className="confirm-pill">
                      <i />
                      Émargement ouvert
                    </span>
                    <span className="confirm-timer">
                      <strong>04:59</strong> restant
                    </span>
                  </div>
                  <div className="confirm-progress">
                    <span />
                  </div>
                  <h3>Mathématiques</h3>
                  <p className="confirm-q">Es-tu présent en cours ?</p>
                  <p className="confirm-sub">
                    Si tu réponds présent, CheckMate signe à ta place sur CESAR.
                  </p>
                  <div className="confirm-actions">
                    <button type="button" className="btn btn--primary" onClick={present}>
                      Je suis présent
                    </button>
                    <button type="button" className="btn btn--subtle" onClick={absent}>
                      Je suis absent
                    </button>
                  </div>
                  <button type="button" className="confirm-link" onClick={manual}>
                    J’ai signé à la main sur CESAR
                  </button>
                  <p className="confirm-foot">Entrée pour valider · Échap pour fermer</p>
                </div>
              </div>
            )}

            {phase === 'signing' && (
              <div className="signing-mock" aria-hidden="true">
                <div className="browser-bar">
                  <span className="frame-dots">
                    <i />
                    <i />
                    <i />
                  </span>
                  <span className="browser-url">cesar.emineo-education.fr</span>
                </div>
                <div className="browser-body">
                  <span className="signing-label">Signature en cours…</span>
                  <SignaturePath drawing className="signature-svg--stage" />
                  <div className="signing-progress">
                    <span />
                  </div>
                </div>
              </div>
            )}

            {phase === 'signed' && (
              <div className="sim-result sim-result--ok">
                <span className="result-icon">
                  <Icon name="check" size={30} />
                </span>
                <h3>Créneau signé</h3>
                <p>
                  Chrome s’est refermé. Rien d’autre à faire avant le prochain créneau.
                </p>
                <span className="result-meta">Détecté puis signé en 12 s</span>
              </div>
            )}

            {phase === 'absent' && (
              <div className="sim-result">
                <span className="result-icon result-icon--muted">
                  <Icon name="close" size={26} />
                </span>
                <h3>Créneau marqué absent</h3>
                <p>Rien n’est signé. La surveillance s’arrête pour ce créneau.</p>
                <span className="result-meta">Aucune signature envoyée</span>
              </div>
            )}

            {phase === 'manual' && (
              <div className="sim-result">
                <span className="result-icon result-icon--muted">
                  <Icon name="pen" size={24} />
                </span>
                <h3>Signature manuelle</h3>
                <p>Tu as signé directement sur CESAR. CheckMate s’arrête pour ce créneau.</p>
                <span className="result-meta">Aucune action de CheckMate</span>
              </div>
            )}
          </div>
        </div>

        <p className="sim-disclaimer">
          Reproduction fidèle des écrans de l’application. Aucun CESAR réel n’est sollicité.
        </p>
      </div>
    </section>
    </div>
  )
}

function Gallery() {
  const [activeId, setActiveId] = useState(captures[0].id)
  const active = captures.find((capture) => capture.id === activeId) ?? captures[0]

  return (
    <div className="hud-section" id="captures">
      <SectionHud index="03" title="Captures réelles" note="CheckMate 1.2.4 · Thème sombre" />
      <section className="section gallery">
      <div className="container">
        <div className="section-head" data-reveal>
          <span className="section-kicker">
            <Icon name="spark" size={15} />
            Captures réelles
          </span>
          <h2>Le produit, sans maquette.</h2>
          <p>
            Toutes les images de cette page sortent de CheckMate 1.2.4, lancement réel et profil de
            démonstration. Thème sombre, comme l’application.
          </p>
        </div>

        <div className="gallery-grid">
          <figure className="gallery-preview" data-reveal>
            <div className="gallery-preview-bar">
              <span className="frame-dots" aria-hidden="true">
                <i />
                <i />
                <i />
              </span>
              <span>{active.title}</span>
              <span className="gallery-preview-tag">{active.tag}</span>
            </div>
            <div className="gallery-image-wrap">
              {captures.map((capture) => (
                <img
                  key={capture.id}
                  src={capture.image}
                  alt={capture.alt}
                  width="2000"
                  height="1125"
                  loading="lazy"
                  className={`gallery-image ${capture.id === active.id ? 'is-active' : ''}`}
                />
              ))}
            </div>
            <figcaption>
              <strong>{active.title}</strong>
              <span>{active.description}</span>
            </figcaption>
          </figure>

          <div className="gallery-list" role="group" aria-label="Choisir une capture">
            {captures.map((capture, index) => {
              const isActive = capture.id === active.id
              return (
                <button
                  key={capture.id}
                  type="button"
                  className={`gallery-item ${isActive ? 'is-active' : ''}`}
                  onClick={() => setActiveId(capture.id)}
                  onMouseEnter={() => setActiveId(capture.id)}
                  onFocus={() => setActiveId(capture.id)}
                  aria-pressed={isActive}
                  data-reveal
                  style={{ '--delay': `${index * 50}ms` }}
                >
                  <img src={capture.image} alt="" width="120" height="84" loading="lazy" />
                  <span>
                    <strong>{capture.title}</strong>
                    <em>{capture.tag}</em>
                  </span>
                </button>
              )
            })}
          </div>
        </div>
      </div>
    </section>
    </div>
  )
}

function Proof() {
  const [activeIndex, setActiveIndex] = useState(0)
  const [run, setRun] = useState(0)
  const [started, setStarted] = useState(false)
  const panelRef = useRef(null)

  useEffect(() => {
    const node = panelRef.current
    if (!node) return undefined
    if (!('IntersectionObserver' in window)) {
      setStarted(true)
      return undefined
    }
    const observer = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (entry.isIntersecting) {
            setStarted(true)
            observer.disconnect()
          }
        })
      },
      { threshold: 0.35 },
    )
    observer.observe(node)
    return () => observer.disconnect()
  }, [])

  const metric = comparisons[activeIndex]
  const rustPct = Math.max(2.5, Math.min(100, (metric.rust / metric.python) * 100))

  const replay = () => setRun((value) => value + 1)

  return (
    <div className="hud-section" id="chiffres">
      <SectionHud index="04" title="Comparateur" note="Python 0.7 face à Rust 1.0" />
      <section className="section proof">
        <div className="container">
          <div className="section-head" data-reveal>
            <span className="section-kicker">
              <Icon name="spark" size={15} />
              Comparateur interactif
            </span>
            <h2>Mesuré, pas promis.</h2>
            <p>
              Choisis une mesure et compare la version 0.7 Python au moteur 1.0 Rust. Les barres
              s’élancent quand la section entre à l’écran.
            </p>
          </div>

          <div
            className={`comparator${started ? ' is-running' : ''}`}
            ref={panelRef}
            data-reveal
          >
            <div className="comparator-bar">
              <div className="comparator-tabs" role="group" aria-label="Choisir une mesure">
                {comparisons.map((item, index) => (
                  <button
                    key={item.id}
                    type="button"
                    className={`comparator-tab${index === activeIndex ? ' is-active' : ''}`}
                    aria-pressed={index === activeIndex}
                    onClick={() => {
                      setActiveIndex(index)
                      replay()
                    }}
                  >
                    {item.tab}
                  </button>
                ))}
              </div>
              <button type="button" className="comparator-replay" onClick={replay}>
                <Icon name="replay" size={14} />
                Relancer la course
              </button>
            </div>

            <div className="comparator-body" key={`${metric.id}-${run}`}>
              <div className="comparator-ratio">
                <span className="ratio-kicker">1.0 Rust face à 0.7 Python</span>
                <strong>{metric.ratio}</strong>
                <span>{metric.detail}</span>
              </div>

              <div className="race">
                <div className="race-row race-row--old">
                  <div className="race-head">
                    <span className="race-name">
                      <i />
                      0.7 Python
                    </span>
                    <span className="race-value">{metric.pythonLabel}</span>
                  </div>
                  <div className="race-track">
                    <span className="race-bar" style={{ '--target': '100' }} />
                  </div>
                </div>
                <div className="race-row race-row--new">
                  <div className="race-head">
                    <span className="race-name">
                      <i />
                      1.0 Rust
                    </span>
                    <span className="race-value">{metric.rustLabel}</span>
                  </div>
                  <div className="race-track">
                    <span className="race-bar" style={{ '--target': `${rustPct}` }} />
                  </div>
                </div>
                <p className="race-note">
                  {metric.label} · {metric.note}
                </p>
              </div>
            </div>
          </div>

          <p className="proof-note" data-reveal>
            <span>
              <strong>10 s</strong> entre deux vérifications · <strong>10 à 15 s</strong> de
              détection typique · <strong>0</strong> requête hors créneau.
            </span>
            <a href={MEASURES_URL}>
              Voir la méthode de mesure
              <Icon name="arrow" size={14} />
            </a>
          </p>
        </div>
      </section>
    </div>
  )
}

function Trust() {
  return (
    <div className="hud-section" id="limites">
      <SectionHud index="05" title="Limites" note="Ce que CheckMate ne fait pas" />
      <section className="section trust">
        <div className="container">
          <div className="section-head" data-reveal>
            <span className="section-kicker">
              <Icon name="shield" size={15} />
              Cadre honnête
            </span>
            <h2>Ce qu’il ne fera jamais.</h2>
            <p>
              CheckMate signe uniquement ta présence, après ton accord. Tout le reste, il ne le
              fait pas.
            </p>
          </div>

          <div className="trust-grid">
            {trustItems.map((item, index) => (
              <article
                className="trust-card"
                key={item.title}
                data-reveal
                style={{ '--delay': `${index * 60}ms` }}
              >
                <span className="trust-icon">
                  <Icon name={item.icon} size={18} />
                </span>
                <h3>{item.title}</h3>
                <p>{item.text}</p>
              </article>
            ))}
          </div>

          <p className="trust-foot" data-reveal>
            En revanche, ce qu’il fait : il attend le bon créneau, vérifie CESAR, te demande ton
            accord, rejoue ta signature et se tait jusqu’au créneau suivant.
          </p>
        </div>
      </section>
    </div>
  )
}

function Versions() {
  return (
    <div className="hud-section" id="versions">
      <SectionHud index="06" title="Versions" note="Majeure, mineure et patch" />
      <section className="section versions">
        <div className="container">
          <div className="section-head" data-reveal>
            <span className="section-kicker">
              <Icon name="spark" size={15} />
              Notes de version
            </span>
            <h2>Ce que chaque version apporte.</h2>
            <p>
              La dernière majeure a changé le moteur, la mineure a renforcé l’assistance à distance,
              le patch a fiabilisé la signature.
            </p>
          </div>

          <div className="release-grid">
            {releases.map((release, index) => (
              <article
                className="release-card"
                key={release.version}
                data-reveal
                style={{ '--delay': `${index * 80}ms` }}
              >
                <div className="release-top">
                  <span className="release-kind">{release.kind}</span>
                  <span className="release-date">{release.date}</span>
                </div>
                <p className="release-version">{release.version}</p>
                <h3>{release.title}</h3>
                <p className="release-text">{release.text}</p>
                <ul className="release-list">
                  {release.bullets.map((bullet) => (
                    <li key={bullet}>
                      <Icon name="check" size={14} />
                      {bullet}
                    </li>
                  ))}
                </ul>
                <a className="release-link" href={release.link}>
                  Voir la release {release.version}
                  <Icon name="arrow" size={14} />
                </a>
              </article>
            ))}
          </div>

          <p className="versions-foot" data-reveal>
            <a className="text-link" href={RELEASES_BASE}>
              Toutes les releases
              <Icon name="arrow" size={14} />
            </a>
          </p>
        </div>
      </section>
    </div>
  )
}

function Faq() {
  return (
    <div className="hud-section" id="faq">
      <SectionHud index="07" title="Questions" note="Tout ce qu’on nous demande" />
      <section className="section faq">
      <div className="container faq-grid">
        <div className="faq-intro" data-reveal>
          <span className="section-kicker">
            <Icon name="spark" size={15} />
            Questions fréquentes
          </span>
          <h2>Tout ce qu’on nous demande.</h2>
          <p>
            Une question qui n’est pas là ? Le guide utilisateur détaille chaque écran et chaque
            réglage.
          </p>
          <a className="text-link" href={GUIDE_URL}>
            Lire le guide utilisateur
            <Icon name="arrow" size={14} />
          </a>
        </div>

        <div className="faq-list" data-reveal style={{ '--delay': '100ms' }}>
          {faq.map((item) => (
            <details key={item.q} className="faq-item">
              <summary>
                <span>{item.q}</span>
                <span className="faq-plus">
                  <Icon name="chevron" size={18} />
                </span>
              </summary>
              <p>{item.a}</p>
            </details>
          ))}
        </div>
      </div>
    </section>
    </div>
  )
}

function FinalCta() {
  return (
    <div className="hud-section" id="installer">
      <SectionHud index="08" title="Installer" note="Windows 10/11 · Linux systemd · MIT" />
      <section className="section cta">
      <div className="container">
        <div className="cta-panel" data-reveal>
          <div className="cta-glow" aria-hidden="true" />
          <h2>Prêt pour ton prochain cours ?</h2>
          <p>
            Installe CheckMate en deux minutes. Gratuit, ouvert, et tes données restent sur ta
            machine.
          </p>
          <div className="cta-actions">
            <a className="btn btn--light btn--lg" href={RELEASES_URL}>
              <Icon name="download" size={18} />
              Télécharger pour Windows
            </a>
            <a className="btn btn--outline-light btn--lg" href={GUIDE_URL}>
              Guide d’installation
            </a>
          </div>
          <p className="cta-note">
            Windows 10/11 · Linux systemd · Licence MIT · SmartScreen : Plus d’infos, puis Exécuter
            quand même.
          </p>
        </div>
      </div>
    </section>
    </div>
  )
}

function Footer() {
  const handleMove = (event) => {
    const footer = event.currentTarget
    const rect = footer.getBoundingClientRect()
    footer.style.setProperty('--fx', `${event.clientX - rect.left}px`)
    footer.style.setProperty('--fy', `${event.clientY - rect.top}px`)
  }

  return (
    <footer className="footer" onMouseMove={handleMove}>
      <div className="footer-beam" aria-hidden="true" />
      <div className="footer-glow" aria-hidden="true" />

      <div className="container footer-inner">
        <div className="footer-top">
          <div className="footer-brand">
            <a className="brand" href="#haut">
              <img src={checkmateImg} alt="" width="28" height="28" />
              <span>CheckMate</span>
            </a>
            <p>
              L’émargement CESAR sans y penser. Local, transparent et ouvert, pour rester concentré
              sur le cours.
            </p>
            <div className="footer-brand-actions">
              <a className="btn btn--primary btn--sm" href={RELEASES_URL}>
                <Icon name="download" size={15} />
                Télécharger
              </a>
              <span className="footer-version">v1.2.4 · Licence MIT</span>
            </div>
          </div>

          <div className="footer-col">
            <h3>Produit</h3>
            <a href={RELEASES_URL}>Télécharger</a>
            <a href="#fonctionnement">Fonctionnement</a>
            <a href="#simulation">Simulation</a>
            <a href="#captures">Captures</a>
            <a href="#chiffres">Chiffres</a>
          </div>

          <div className="footer-col">
            <h3>Ressources</h3>
            <a href={GUIDE_URL}>Guide utilisateur</a>
            <a href={REPO_URL}>Code source</a>
            <a href={MEASURES_URL}>Mesures 1.0</a>
            <a href={`${REPO_URL}/releases`}>Notes de version</a>
          </div>

          <div className="footer-col">
            <h3>Légal</h3>
            <a href={PRIVACY_URL}>Confidentialité</a>
            <a href={LEGAL_URL}>Mentions légales</a>
            <a href={`${REPO_URL}/blob/main/LICENSE`}>Licence MIT</a>
            <a href={`${REPO_URL}/issues`}>Signaler un problème</a>
          </div>
        </div>

        <div className="footer-bottom">
          <span>© 2026 CheckMate</span>
          <span className="footer-legal">
            Non affilié à CESAR, Emineo Education ou ton établissement.
          </span>
          <a className="footer-top-link" href="#haut">
            Retour en haut
            <span aria-hidden="true">↑</span>
          </a>
        </div>
      </div>

      <div className="footer-wordmark" aria-hidden="true">
        CheckMate
      </div>
    </footer>
  )
}

export default function App() {
  useScrollReveal()
  useSmoothScroll()

  return (
    <>
      <ScrollRuler />
      <Snowfall />
      <Nav />
      <main onMouseMove={handleSpotlight}>
        <Hero />
        <Metrics />
        <Features />
        <Marquee />
        <Simulator />
        <Gallery />
        <Proof />
        <Trust />
        <Versions />
        <Faq />
        <FinalCta />
      </main>
      <Footer />
    </>
  )
}
