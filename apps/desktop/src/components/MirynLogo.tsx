import { useMirynStore } from '../stores/useMirynStore';

export function MirynLogo({
  size = 28,
  forceDark = false,
  backed = false,
}: {
  size?: number;
  forceDark?: boolean;
  backed?: boolean;
}) {
  const dark = useMirynStore((state) => state.theme === 'dark') || forceDark;
  if (backed) {
    return (
      <svg
        className="v5c-logo block shrink-0"
        xmlns="http://www.w3.org/2000/svg"
        viewBox="0 0 100 100"
        width={size}
        height={size}
        fill="none"
        shapeRendering="geometricPrecision"
        aria-label="Miryn"
      >
        <defs>
          <linearGradient id="miryn-tile-bg" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="#171C28" />
            <stop offset="100%" stopColor="#0C0F16" />
          </linearGradient>
        </defs>
        <rect x="3" y="3" width="94" height="94" rx="22" fill="url(#miryn-tile-bg)" stroke="rgba(203,213,225,0.24)" strokeWidth="3" />
        <g transform="translate(50 50) scale(0.8) translate(-50 -50)">
          <path d="M18 80 V26 A8 8 0 0 1 26 18 H34 L50 50 L44 62 L32 38 V80 Z" fill="#F8FAFC" />
          <path d="M26 80 V26 L32 38 V80 Z" fill="#CBD5E1" />
          <path d="M26 18 H34 L50 50 L47 56 L26 26 Z" fill="#FFFFFF" />
          <path d="M65 18 H74 A8 8 0 0 1 82 26 V80 H68 V31 L62 44 H52 Z" fill="#38BDF8" />
          <path d="M65 18 H71 L57 44 H52 Z" fill="#7DD3FC" />
          <path d="M68 31 L74 18 V80 H68 Z" fill="#0EA5E9" />
        </g>
      </svg>
    );
  }
  return (
    <svg className="v5c-logo block shrink-0" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width={size} height={size} fill="none" shapeRendering="geometricPrecision" aria-label="Miryn">
      <path d="M18 80 V26 A8 8 0 0 1 26 18 H34 L50 50 L44 62 L32 38 V80 Z" fill={dark ? '#F4F4F5' : '#18181B'} />
      <path d="M26 80 V26 L32 38 V80 Z" fill={dark ? '#D4D4D8' : '#09090B'} />
      <path d="M26 18 H34 L50 50 L47 56 L26 26 Z" fill={dark ? '#FFFFFF' : '#27272A'} />
      <path d="M65 18 H74 A8 8 0 0 1 82 26 V80 H68 V31 L62 44 H52 Z" fill={dark ? '#38BDF8' : '#0284C7'} />
      <path d="M65 18 H71 L57 44 H52 Z" fill={dark ? '#7DD3FC' : '#38BDF8'} />
      <path d="M68 31 L74 18 V80 H68 Z" fill={dark ? '#0EA5E9' : '#0369A1'} />
    </svg>
  );
}
