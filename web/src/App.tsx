import React, { lazy } from 'react';
import { BrowserRouter, Routes, Route, Navigate } from 'react-router-dom';
import Layout from './components/Layout';
import { AppErrorBoundary } from './components/AppErrorBoundary';

// Lazy load all pages for code splitting
const Start = lazy(() => import('./pages/Start'));
const Welcome = lazy(() => import('./pages/Welcome'));
const Init = lazy(() => import('./pages/Init'));
const Dashboard = lazy(() => import('./pages/Dashboard'));
const Tools = lazy(() => import('./pages/config/Tools'));
const Standards = lazy(() => import('./pages/config/Standards'));
const Skills = lazy(() => import('./pages/config/Skills'));
const Hooks = lazy(() => import('./pages/config/Hooks'));
const O2 = lazy(() => import('./pages/ops/O2'));
const Sessions = lazy(() => import('./pages/ops/Sessions'));
const Settings = lazy(() => import('./pages/config/Settings'));
const Prd = lazy(() => import('./pages/Prd'));
const Plan = lazy(() => import('./pages/Plan'));
const Apply = lazy(() => import('./pages/Apply'));
const Console = lazy(() => import('./pages/ops/Console'));
const Inbox = lazy(() => import('./pages/ops/Inbox'));
const Registry = lazy(() => import('./pages/ops/Registry'));
const Live = lazy(() => import('./pages/ops/Live'));
const Locks = lazy(() => import('./pages/ops/Locks'));
const Diagnostics = lazy(() => import('./pages/ops/Diagnostics'));
const Logs = lazy(() => import('./pages/ops/Logs'));
const Worktrees = lazy(() => import('./pages/ops/Worktrees'));
const WorktreeTerminal = lazy(() => import('./pages/ops/WorktreeTerminal'));
const WorkerDetail = lazy(() => import('./pages/ops/WorkerDetail'));
const Backups = lazy(() => import('./pages/ops/Backups'));
const Git = lazy(() => import('./pages/ops/Git'));
const Trust = lazy(() => import('./pages/ops/Trust'));
const SkillRunner = lazy(() => import('./pages/ops/SkillRunner'));
const SkillsCatalog = lazy(() => import('./pages/ops/SkillsCatalog'));
const Help = lazy(() => import('./pages/Help'));
const About = lazy(() => import('./pages/About'));

const App: React.FC = () => {
  return (
    <AppErrorBoundary>
    <BrowserRouter>
      <Routes>
        <Route path="/" element={<Layout />}>
          {/* Index route redirects to /welcome */}
          <Route index element={<Start />} />
          
          <Route path="welcome" element={<Welcome />} />
          <Route path="init" element={<Init />} />
          <Route path="dashboard" element={<Dashboard />} />
          
          {/* Config group */}
          <Route path="config">
            <Route path="tools" element={<Tools />} />
            <Route path="standards" element={<Standards />} />
            <Route path="skills" element={<Skills />} />
            <Route path="hooks" element={<Hooks />} />
            <Route path="settings" element={<Settings />} />
            <Route path="sessions" element={<Sessions />} />
            {['overview', 'memory', 'context', 'compaction', 'code-intelligence', 'tuning', 'o2'].map(path => <Route key={path} path={path} element={<O2 />} />)}
          </Route>

          {/* Workflow stages */}
          <Route path="prd" element={<Prd />} />
          <Route path="plan" element={<Plan />} />
          <Route path="apply" element={<Apply />} />

          {/* Ops group */}
          <Route path="ops">
            <Route path="console" element={<Console />} />
            <Route path="registry" element={<Registry />} />
            <Route path="inbox" element={<Navigate to="approvals" replace />} />
            <Route path="inbox/approvals" element={<Inbox key="approvals" section="approvals" />} />
            <Route path="inbox/decisions" element={<Inbox key="decisions" section="decisions" />} />
            <Route path="worktrees" element={<Worktrees />} />
            <Route path="worktrees/create" element={<div className="p-10 text-center">Worktree Creation Wizard - Coming Soon</div>} />
            <Route path="worktrees/:id" element={<WorktreeTerminal />} />
            <Route path="worker/:id" element={<WorkerDetail />} />
            <Route path="live" element={<Live />} />
            <Route path="sessions" element={<Sessions />} />
            {['overview', 'memory', 'context', 'compaction', 'code-intelligence', 'tuning', 'o2'].map(path => <Route key={path} path={path} element={<O2 />} />)}
            <Route path="locks" element={<Locks />} />
            <Route path="diagnostics" element={<Diagnostics />} />
            <Route path="logs" element={<Logs />} />
            <Route path="backups" element={<Backups />} />
            <Route path="git" element={<Git />} />
            <Route path="trust" element={<Trust />} />
            <Route path="skill-runner" element={<SkillRunner />} />
            <Route path="skills-catalog" element={<SkillsCatalog />} />
          </Route>

          {/* Utility / Info */}
          <Route path="help" element={<Help />} />
          <Route path="about" element={<About />} />
          
          {/* Catch-all route redirects back to /dashboard */}
          <Route path="*" element={<Navigate to="/dashboard" replace />} />
        </Route>
      </Routes>
    </BrowserRouter>
    </AppErrorBoundary>
  );
};

export default App;
