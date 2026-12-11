### Install node 16 (or newer)
```
curl -s https://deb.nodesource.com/setup_16.x | sudo bash
apt-get install nodejs npm
npm i -g npm@8
```

## Install GLIDE package and build the example
```
cd valkey-glide/examples/node
npm ci
npx tsc
```

## Run
To run the example (make sure redis/valkey server is available at the address used in the example):
```
cd valkey-glide/examples/node
node index.js
```

To run the Pub/Sub example, which shows a subscriber with a callback, a subscriber that subscribes at runtime and reads messages with `getPubSubMessage()`, and a publisher:
```
cd valkey-glide/examples/node
node pubsub_example.js
```
