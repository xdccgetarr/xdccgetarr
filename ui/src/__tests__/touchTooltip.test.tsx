import { fireEvent, render, screen } from '@testing-library/react';
import React from 'react';
import App from 'App/App';
import Icon from 'Components/Icon';
import IconButton from 'Components/Link/IconButton';
import TableHeaderCell from 'Components/Table/TableHeaderCell';
import { icons } from 'Helpers/Props';

const tap = (element: Element, pointerType = 'touch') => fireEvent.pointerUp(element, { pointerType });
const bubble = () => screen.getByRole('status').textContent;

// in the whole app: what counts is that it listens there
function renderWithApp(children: React.ReactNode) {
  render(
    <>
      <App />
      {children}
    </>
  );
}

beforeEach(() => {
  vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})));
});

afterEach(() => vi.unstubAllGlobals());

describe('a tap on a touch screen', () => {
  it('shows the title as plain text, until a tap elsewhere, a scroll or Escape', () => {
    const text = '<b>Queued</b> #3';
    const onKeyDown = vi.fn();
    window.addEventListener('keydown', onKeyDown);
    renderWithApp(<Icon name={icons.QUEUED} title={text} />);
    const icon = screen.getByTitle(text).querySelector('svg')!;

    tap(icon, 'mouse');
    expect(bubble()).toBe('');

    for (const close of [
      () => tap(document.body),
      () => fireEvent.scroll(document.body),
      () => fireEvent.keyDown(document.body, { key: 'Escape' }),
    ]) {
      tap(icon);
      expect(bubble()).toBe(text);
      tap(screen.getByText(text));
      expect(bubble()).toBe(text);
      close();
      expect(bubble()).toBe('');
    }

    // the window under the bubble stays open
    expect(onKeyDown).not.toHaveBeenCalled();
    window.removeEventListener('keydown', onKeyDown);
  });

  it('leaves buttons, links and sortable columns alone', () => {
    renderWithApp(
      <div title="around">
        <IconButton name={icons.REMOVE} title="button" />
        <a href="#x" title="link">link</a>
        <table>
          <thead>
            <tr>
              <TableHeaderCell name="size" columnLabel="column" isSortable={true}>Size</TableHeaderCell>
            </tr>
          </thead>
        </table>
      </div>
    );

    for (const title of ['button', 'link', 'column']) {
      tap(screen.getByTitle(title));
      expect(bubble()).toBe('');
    }
  });
});
