class CommandPaletteStore {
  isOpen = $state(false);
  initialQuery = $state('');

  open(query = '') {
    this.initialQuery = query;
    this.isOpen = true;
  }

  close() {
    this.isOpen = false;
    this.initialQuery = '';
  }

  toggle() {
    if (this.isOpen) {
      this.close();
    } else {
      this.open();
    }
  }
}

export const commandPalette = new CommandPaletteStore();
