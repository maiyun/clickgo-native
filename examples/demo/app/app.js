import * as clickgo from 'clickgo';
import main from './form/main.js';

export default class extends clickgo.core.AbstractApp {

    async main(data) {
        await this.run(await clickgo.form.create(this, main, data));
    }

}
