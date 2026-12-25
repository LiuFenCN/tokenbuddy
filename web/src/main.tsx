import { createRoot } from 'react-dom/client';
import App from './App';
import './style.css';

// 不用 StrictMode：它会让 useEffect 跑两次，
// 开发环境里 WS 会连两条、回放会 apply 两遍 —— 调试事件流时是纯噪声
createRoot(document.getElementById('root')!).render(<App />);
